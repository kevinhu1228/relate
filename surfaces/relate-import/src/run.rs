//! One import run: nodes first (building the id map), then relationships
//! resolved against it, then the checkpoint and an empty WAL (ADR-0724).

use std::collections::HashMap;
use std::time::Instant;

use relate_catalog::IndexDef;
use relate_core::Value;

use crate::error::{ImportError, Location, Result};
use crate::graph::GraphBuilder;
use crate::graph_type::TypeDraft;
use crate::header::{
    coerce, group_labels, group_text, infer, looks_like_header, parse_column, Cell, Column,
    PropType, Role,
};
use crate::mapping::{split_inline_mapping, Mapping};
use crate::mapping_file::resolve_mapping;
use crate::report::{peak_rss_bytes, GroupSchema, Report};
use crate::row::Row;
use crate::source::{expand, open, Input};

/// Rows sampled to infer untyped column types.
const SAMPLE_ROWS: usize = 1000;
const PROGRESS_EVERY: u64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnError {
    Fail,
    Skip,
}

#[derive(Debug, Clone)]
pub struct FileGroup {
    /// Labels (`A:B`) for node files, the type for relationship files; may
    /// be empty when the file carries `:LABEL` / `:TYPE` columns.
    pub tag: String,
    pub files: Vec<String>,
    /// An inline `{header=COLUMN;...}` mapping for the group's Parquet files.
    pub mapping: Option<Mapping>,
}

/// Parse `TAG=file[,file...]`. A left side containing a path separator is
/// not a tag (`https://h/x?a=b` stays one file spec).
pub fn parse_group(arg: &str) -> Result<FileGroup> {
    // decided by position: a leading `{` is a tagless inline mapping, and a
    // left side holding a path separator is part of a URL or path
    let arg = arg.trim_start();
    let (tag, files) = match arg.split_once('=') {
        Some((tag, files)) if !arg.starts_with('{') && !tag.contains(['/', '\\']) => {
            (tag.trim(), files.trim_start())
        }
        _ => ("", arg),
    };
    let (mapping, files) = match split_inline_mapping(files)
        .map_err(|e| ImportError::Usage(format!("'{arg}': {e}")))?
    {
        Some((mapping, rest)) => (Some(mapping), rest),
        None => (None, files),
    };
    let files: Vec<String> = files
        .split(',')
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .map(String::from)
        .collect();
    if files.is_empty() {
        return Err(ImportError::Usage(format!(
            "'{arg}' names no file; use TAG=FILE[,FILE...]"
        )));
    }
    Ok(FileGroup {
        tag: tag.to_string(),
        files,
        mapping,
    })
}

#[derive(Debug, Clone)]
pub struct Options {
    pub database: String,
    pub nodes: Vec<FileGroup>,
    pub relationships: Vec<FileGroup>,
    pub on_error: OnError,
    pub check: bool,
    pub progress: bool,
    /// A CSV cell equal to this text is a null (`--null`).
    pub null: Option<String>,
    /// Derive and install a graph type from the headers (`--graph-type`,
    /// ADR-0751).
    pub graph_type: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Nodes,
    Rels,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Nodes => "nodes",
            Self::Rels => "relationships",
        }
    }
}

/// A group's resolved column roles, found once: rows read a field, never
/// search the columns.
struct Endpoint {
    idx: usize,
    group: Option<String>,
}

enum Shape {
    Node(Endpoint),
    Rel { start: Endpoint, end: Endpoint },
}

struct Layout {
    columns: Vec<Column>,
    shape: Shape,
    /// Indexes of the `:LABEL` (nodes) and `:TYPE` (relationships) columns.
    extras: Vec<usize>,
}

impl Layout {
    /// `resolve` has checked the id/start/end columns exist exactly once;
    /// this reads them into the typed shape (a missing one is a typed error,
    /// not a panic).
    fn new(columns: Vec<Column>, kind: Kind, file: &str) -> Result<Self> {
        let (mut id, mut start, mut end) = (None, None, None);
        let mut extras = Vec::new();
        for (idx, c) in columns.iter().enumerate() {
            match &c.role {
                Role::Label if kind == Kind::Nodes => extras.push(idx),
                Role::Type if kind == Kind::Rels => extras.push(idx),
                Role::Label | Role::Type => {
                    return Err(ImportError::validation(
                        Location {
                            file: file.to_string(),
                            column: Some(display_name(c)),
                            line: None,
                        },
                        "a :LABEL column belongs in a node file and a :TYPE column in a relationship file",
                    ))
                }
                Role::Id(g) => {
                    id = Some(Endpoint {
                        idx,
                        group: g.clone(),
                    })
                }
                Role::StartId(g) => {
                    start = Some(Endpoint {
                        idx,
                        group: g.clone(),
                    })
                }
                Role::EndId(g) => {
                    end = Some(Endpoint {
                        idx,
                        group: g.clone(),
                    })
                }
                _ => {}
            }
        }
        let shape = match (kind, id, start, end) {
            (Kind::Nodes, Some(id), _, _) => Shape::Node(id),
            (Kind::Rels, _, Some(start), Some(end)) => Shape::Rel { start, end },
            _ => {
                return Err(ImportError::validation(
                    Location {
                        file: file.to_string(),
                        ..Location::default()
                    },
                    "the header lacks its id (nodes) or start and end (relationships) columns",
                ))
            }
        };
        Ok(Self {
            columns,
            shape,
            extras,
        })
    }
}

/// Read a file's header and sample its first rows. `None`: the file holds
/// no data and fixes no schema yet. A Parquet file's own column names must
/// match the group's header: a reordered file would map values to the wrong
/// properties.
fn prime(
    input: &mut Input,
    header: &mut Option<Vec<String>>,
    path: &str,
    resolved: bool,
) -> Result<Option<Vec<Row>>> {
    let mut pending = Vec::new();
    let names = input.parquet_columns();
    let first = input.next_row()?;
    if let Some(names) = names {
        match header {
            Some(h) if *h != names => {
                return Err(ImportError::validation(
                    Location {
                        file: path.to_string(),
                        ..Location::default()
                    },
                    format!("columns {names:?} differ from the group's first file {h:?}"),
                ))
            }
            _ => *header = Some(names),
        }
        pending.extend(first);
    } else if let Some(first) = first {
        let fields: Vec<String> = first
            .cells
            .iter()
            .map(|c| {
                if let Cell::Str(s) = c {
                    s.clone()
                } else {
                    String::new()
                }
            })
            .collect();
        if header.as_deref() == Some(&fields[..]) {
            // a repeated header line in a later file
        } else if header.is_some() && looks_like_header(&fields) {
            return Err(ImportError::validation(
                Location {
                    file: path.to_string(),
                    line: Some(first.line),
                    column: None,
                },
                format!(
                    "this file's header {fields:?} differs from the group's {:?}",
                    header.as_deref().unwrap_or_default()
                ),
            ));
        } else if !resolved && header.is_none() && looks_like_header(&fields) {
            *header = Some(fields);
        } else {
            pending.push(first);
        }
    }
    while !resolved && pending.len() < SAMPLE_ROWS {
        match input.next_row()? {
            Some(row) => pending.push(row),
            None => break,
        }
    }
    Ok((resolved || !pending.is_empty()).then_some(pending))
}

#[derive(Hash, PartialEq, Eq)]
enum IdKey {
    Int(i64),
    Str(Box<str>),
}

impl std::fmt::Display for IdKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Int(i) => write!(f, "{i}"),
            Self::Str(s) => f.write_str(s),
        }
    }
}

/// An id cell as the map key: an int, a string, or why it is not one.
fn id_key(cell: &Cell, col: &Column, what: &str) -> std::result::Result<IdKey, String> {
    match coerce(cell, col.prop_type(), false) {
        Ok(Some(Value::Int(i))) => Ok(IdKey::Int(i)),
        Ok(Some(Value::String(s))) => Ok(IdKey::Str(s.as_ref().into())),
        Ok(None) => Err(format!(
            "column '{}': the {what} is empty",
            display_name(col)
        )),
        Ok(Some(_)) => Err(format!(
            "column '{}': the {what} must be an int or a string",
            display_name(col)
        )),
        Err(e) => Err(format!("column '{}': {e}", display_name(col))),
    }
}

/// Where rows go: counted only (`--check`), or built into spill files. The
/// mode is chosen once, in `run`; the row path never branches on it.
enum Sink {
    Count { nodes: i64 },
    Build(Box<GraphBuilder>),
}

impl Sink {
    fn add_node(&mut self, labels: &[String], props: &[(String, Value)]) -> Result<i64> {
        match self {
            Self::Count { nodes } => {
                *nodes += 1;
                Ok(*nodes - 1)
            }
            Self::Build(b) => b.add_node(labels, props).map_err(ImportError::fatal),
        }
    }

    fn add_rel(&mut self, start: i64, end: i64, ty: &str, props: &[(String, Value)]) -> Result<()> {
        match self {
            Self::Count { .. } => Ok(()),
            Self::Build(b) => b
                .add_rel(start, end, ty, props)
                .map(|_| ())
                .map_err(ImportError::fatal),
        }
    }
}

struct Run<'a> {
    opts: &'a Options,
    sink: Sink,
    ids: HashMap<(u32, IdKey), i64>,
    groups: HashMap<Option<String>, u32>,
    report: Report,
    indexes: Vec<IndexDef>,
    /// The graph type's declarations, collected when `--graph-type` is set.
    draft: Option<TypeDraft>,
}

pub fn run(opts: &Options) -> Result<Report> {
    let started = Instant::now();
    if opts.nodes.is_empty() {
        return Err(ImportError::Usage(
            "no input: pass --nodes TAG=FILE[,FILE...] (and --relationships TYPE=FILE...)".into(),
        ));
    }
    let sink = if opts.check {
        Sink::Count { nodes: 0 }
    } else {
        refuse_existing(&opts.database)?;
        Sink::Build(Box::new(GraphBuilder::new().map_err(ImportError::fatal)?))
    };
    let mut run = Run {
        opts,
        sink,
        ids: HashMap::new(),
        groups: HashMap::new(),
        report: Report {
            check: opts.check,
            store: opts.database.clone(),
            ..Report::default()
        },
        indexes: Vec::new(),
        draft: opts.graph_type.then(TypeDraft::default),
    };
    for group in &opts.nodes {
        run.group(group, Kind::Nodes)?;
    }
    for group in &opts.relationships {
        run.group(group, Kind::Rels)?;
    }
    let Run {
        sink,
        mut report,
        indexes,
        draft,
        ..
    } = run;
    if let Some(draft) = draft {
        report.graph_type = Some(draft.spec(&report.nodes_by_label)?);
    }
    report.indexes = indexes
        .iter()
        .map(|i| format!(":{}({})", i.label, i.property))
        .collect();
    if let Sink::Build(builder) = sink {
        crate::store::publish(
            &opts.database,
            *builder,
            indexes,
            report.graph_type.as_deref(),
        )?;
    }
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    report.peak_rss_bytes = peak_rss_bytes();
    Ok(report)
}

fn refuse_existing(path: &str) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(ImportError::Conflict(format!(
            "'{path}' already exists; import builds a new store: choose a new --database path or remove it"
        )));
    }
    Ok(())
}

fn at(file: &str, line: u64) -> Location {
    Location {
        file: file.to_string(),
        line: Some(line),
        column: None,
    }
}

impl Run<'_> {
    fn reject(&mut self, file: &str, line: u64, reason: String) -> Result<()> {
        match self.opts.on_error {
            OnError::Fail => Err(ImportError::validation(
                at(file, line),
                format!("{reason}; fix the row or pass --on-error skip"),
            )),
            OnError::Skip => {
                self.report.reject(file, line, reason);
                Ok(())
            }
        }
    }

    fn group_id(&mut self, group: Option<&str>) -> u32 {
        let next = crate::codec::to_u32(self.groups.len());
        *self.groups.entry(group.map(String::from)).or_insert(next)
    }

    fn group(&mut self, group: &FileGroup, kind: Kind) -> Result<()> {
        let files = group
            .files
            .iter()
            .map(|f| expand(f))
            .collect::<Result<Vec<_>>>()?
            .concat();
        let (mapping, files) =
            resolve_mapping(group.mapping.as_ref(), files, self.opts.null.as_deref())?;
        let mut header: Option<Vec<String>> = None;
        let mut layout: Option<Layout> = None;
        let mut layout_file = "";
        let nodes_before = self.report.nodes;
        let mut schema = GroupSchema {
            kind: kind.as_str(),
            tag: group.tag.clone(),
            files: files.clone(),
            columns: Vec::new(),
        };
        for path in &files {
            let mut input = open(path, self.opts.null.as_deref())?;
            if let Some(mapping) = &mapping {
                input.apply_mapping(mapping)?;
            }
            let Some(pending) = prime(&mut input, &mut header, path, layout.is_some())? else {
                continue; // a header-only (or empty) file heads the files after it
            };
            if layout.is_none() {
                let resolved = resolve(header.as_deref(), &pending, kind, path)?;
                schema.columns = resolved
                    .iter()
                    .map(|c| (display_name(c), c.prop_type().label()))
                    .collect();
                layout = Some(Layout::new(resolved, kind, path)?);
                layout_file = path;
            }
            let layout = layout.as_ref().expect("resolved above");
            if let Shape::Node(id) = &layout.shape {
                // declared by the header, not by the first accepted row
                self.group_id(id.group.as_deref());
            }
            if kind == Kind::Rels {
                self.check_groups(&layout.columns, path)?;
            }
            self.stream(group, layout, path, pending, input)?;
        }
        let Some(Layout { columns, shape, .. }) = layout else {
            return Err(ImportError::validation(
                Location {
                    file: group.files.join(","),
                    ..Location::default()
                },
                "no data rows found; the files hold only a header or nothing",
            ));
        };
        if kind == Kind::Nodes {
            self.schema_entries(group, &columns);
        }
        self.declare(layout_file, group, &columns, &shape, nodes_before)?;
        self.report.schema.push(schema);
        Ok(())
    }

    /// Feed one file's rows (the sampled `pending` rows first) to the row
    /// handler of its kind.
    fn stream(
        &mut self,
        group: &FileGroup,
        layout: &Layout,
        path: &str,
        pending: Vec<Row>,
        mut input: Input,
    ) -> Result<()> {
        let mut rows = pending.into_iter();
        let mut count = 0u64;
        while let Some(row) = match rows.next() {
            Some(r) => Some(r),
            None => input.next_row()?,
        } {
            match &layout.shape {
                Shape::Node(id) => self.node_row(group, layout, id, &row, path)?,
                Shape::Rel { start, end } => {
                    self.rel_row(group, layout, [start, end], &row, path)?
                }
            }
            count += 1;
            if self.opts.progress && count.is_multiple_of(PROGRESS_EVERY) {
                eprintln!(
                    "{}",
                    serde_json::json!({"progress": {"file": path, "rows": count}})
                );
            }
        }
        Ok(())
    }

    /// A relationship header naming an id group no node file declared is a
    /// structural error, not a per-row one: name the declared groups once.
    fn check_groups(&self, columns: &[Column], file: &str) -> Result<()> {
        for col in columns {
            let (Role::StartId(g) | Role::EndId(g)) = &col.role else {
                continue;
            };
            if !self.groups.contains_key(g) {
                let mut declared: Vec<&str> = self.groups.keys().map(group_text).collect();
                declared.sort_unstable();
                return Err(ImportError::validation(
                    Location { file: file.to_string(), column: Some(display_name(col)), line: None },
                    format!(
                        "no node file declares the id group '{}' (declared: {}); fix the header or the node file's :ID(group)",
                        group_text(g),
                        declared.join(", ")
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Hand a finished group's declarations to the graph-type draft
    /// (`--graph-type`, ADR-0751); `nodes_before` is the node count before
    /// the group's rows.
    fn declare(
        &mut self,
        file: &str,
        group: &FileGroup,
        columns: &[Column],
        shape: &Shape,
        nodes_before: u64,
    ) -> Result<()> {
        let Some(draft) = &mut self.draft else {
            return Ok(());
        };
        match shape {
            Shape::Node(id) => {
                let accepted = self.report.nodes - nodes_before;
                draft.node_group(file, &group.tag, columns, (id.idx, &id.group), accepted)
            }
            Shape::Rel { start, end } => {
                draft.rel_group(file, columns, [&start.group, &end.group]);
                Ok(())
            }
        }
    }

    /// Schema entries (ADR-0724): a range index on each named id property of
    /// each declared label, so id lookups are indexed from the first open.
    /// Under `--graph-type` the first label's index is the key's own backing
    /// index (ADR-0751), so it is not created twice.
    fn schema_entries(&mut self, group: &FileGroup, columns: &[Column]) {
        let Some(id) = columns
            .iter()
            .find(|c| matches!(c.role, Role::Id(_)) && !c.name.is_empty())
        else {
            return;
        };
        // under --graph-type the identifying label's index is the key's own
        let keyed = self.draft.as_ref().and(group_labels(&group.tag).next());
        for label in group_labels(&group.tag).filter(|l| Some(*l) != keyed) {
            let name = format!("import_{label}_{}", id.name);
            if !self.indexes.iter().any(|i| i.name == name) {
                self.indexes.push(IndexDef {
                    name,
                    label: label.to_string(),
                    property: id.name.clone(),
                });
            }
        }
    }

    fn props(
        &self,
        columns: &[Column],
        row: &Row,
    ) -> std::result::Result<Vec<(String, Value)>, String> {
        let mut props = Vec::new();
        for (col, cell) in columns.iter().zip(&row.cells) {
            let stored = match col.role {
                Role::Prop => true,
                Role::Id(_) => !col.name.is_empty(),
                _ => false,
            };
            if !stored {
                continue;
            }
            let ty = col.prop_type();
            match coerce(cell, ty, col.array) {
                Ok(Some(v)) => props.push((col.name.clone(), v)),
                Ok(None) => {}
                Err(e) => return Err(format!("column '{}': {e}", display_name(col))),
            }
        }
        Ok(props)
    }

    /// Reject a row whose width differs from the header's; `false`: it was
    /// rejected (and recorded under `--on-error skip`).
    fn row_fits(&mut self, columns: &[Column], row: &Row, file: &str) -> Result<bool> {
        if row.cells.len() == columns.len() {
            return Ok(true);
        }
        let reason = format!(
            "{} fields but the header has {}",
            row.cells.len(),
            columns.len()
        );
        self.reject(file, row.line, reason)?;
        Ok(false)
    }

    fn node_row(
        &mut self,
        group: &FileGroup,
        layout: &Layout,
        id: &Endpoint,
        row: &Row,
        file: &str,
    ) -> Result<()> {
        let columns = &layout.columns[..];
        if !self.row_fits(columns, row, file)? {
            return Ok(());
        }
        let (idx, id_group) = (id.idx, &id.group);
        let id_col = &columns[idx];
        let key = match id_key(&row.cells[idx], id_col, "id") {
            Ok(k) => k,
            Err(e) => return self.reject(file, row.line, e),
        };
        let gid = self.group_id(id_group.as_deref());
        let slot = (gid, key);
        if self.ids.contains_key(&slot) {
            return self.reject(
                file,
                row.line,
                format!("duplicate id in group '{}'", group_text(id_group)),
            );
        }
        let props = match self.props(columns, row) {
            Ok(p) => p,
            Err(e) => return self.reject(file, row.line, e),
        };
        let labels = match node_labels(group, layout, row) {
            Ok(l) => l,
            Err(reason) => return self.reject(file, row.line, reason),
        };
        let node = self.sink.add_node(&labels, &props)?;
        self.ids.insert(slot, node);
        self.report.nodes += 1;
        for l in &labels {
            *self.report.nodes_by_label.entry(l.clone()).or_default() += 1;
        }
        Ok(())
    }

    fn rel_row(
        &mut self,
        group: &FileGroup,
        layout: &Layout,
        endpoints: [&Endpoint; 2],
        row: &Row,
        file: &str,
    ) -> Result<()> {
        let columns = &layout.columns[..];
        if !self.row_fits(columns, row, file)? {
            return Ok(());
        }
        let mut ends = [0i64; 2];
        let mut rel_type = group.tag.clone();
        for (slot, Endpoint { idx, group: g }) in endpoints.into_iter().enumerate() {
            let col = &columns[*idx];
            let key = match id_key(&row.cells[*idx], col, "endpoint id") {
                Ok(k) => k,
                Err(e) => return self.reject(file, row.line, e),
            };
            let probe = (self.groups[g], key);
            match self.ids.get(&probe) {
                Some(id) => ends[slot] = *id,
                None => {
                    return self.reject(
                        file,
                        row.line,
                        format!(
                            "column '{}': no node with id {} in group '{}'",
                            display_name(col),
                            probe.1,
                            group_text(g)
                        ),
                    );
                }
            }
        }
        for &i in &layout.extras {
            match &row.cells[i] {
                Cell::Str(s) if !s.is_empty() => rel_type = s.clone(),
                Cell::Str(_) | Cell::Null => {}
                other => {
                    let reason = format!("column ':TYPE': a {} value is not text", other.kind());
                    return self.reject(file, row.line, reason);
                }
            }
        }
        if rel_type.is_empty() {
            return self.reject(
                file,
                row.line,
                "no relationship type; use --relationships TYPE=FILE or a :TYPE column".into(),
            );
        }
        let props = match self.props(columns, row) {
            Ok(p) => p,
            Err(e) => return self.reject(file, row.line, e),
        };
        if let Some(draft) = &mut self.draft {
            draft.saw_type(&rel_type);
        }
        self.sink.add_rel(ends[0], ends[1], &rel_type, &props)?;
        self.report.relationships += 1;
        *self
            .report
            .relationships_by_type
            .entry(rel_type)
            .or_default() += 1;
        Ok(())
    }
}

/// A node's labels: its group's tag, then its `:LABEL` values, each once.
fn node_labels(
    group: &FileGroup,
    layout: &Layout,
    row: &Row,
) -> std::result::Result<Vec<String>, String> {
    let mut labels: Vec<String> = Vec::new();
    group_labels(&group.tag).for_each(|l| push_label(&mut labels, l));
    for &i in &layout.extras {
        match &row.cells[i] {
            Cell::Str(s) => s
                .split(crate::header::ARRAY_DELIMITER)
                .filter(|l| !l.is_empty())
                .for_each(|l| push_label(&mut labels, l)),
            Cell::Null => {}
            other => {
                return Err(format!(
                    "column ':LABEL': a {} value is not text",
                    other.kind()
                ))
            }
        }
    }
    Ok(labels)
}

/// Add `label` to a node's labels unless it has it: a label named twice (`A:A`,
/// or a `:LABEL` value the tag already names) is one label.
fn push_label(labels: &mut Vec<String>, label: &str) {
    if !labels.iter().any(|l| l == label) {
        labels.push(label.to_string());
    }
}

fn display_name(c: &Column) -> String {
    match &c.role {
        Role::Id(g) => format!("{}:ID({})", c.name, group_text(g)),
        Role::StartId(g) => format!(":START_ID({})", group_text(g)),
        Role::EndId(g) => format!(":END_ID({})", group_text(g)),
        Role::Label => ":LABEL".into(),
        Role::Type => ":TYPE".into(),
        Role::Ignore => ":IGNORE".into(),
        Role::Prop => c.name.clone(),
    }
}

/// Turn a header (or its absence) plus a sample into the group's columns.
fn resolve(
    header: Option<&[String]>,
    sample: &[Row],
    kind: Kind,
    file: &str,
) -> Result<Vec<Column>> {
    let bad = |message: String| {
        ImportError::validation(
            Location {
                file: file.into(),
                ..Location::default()
            },
            message,
        )
    };
    let width = sample.first().map_or(0, |r| r.cells.len());
    let mut cols: Vec<Column> = match header {
        Some(fields) => fields
            .iter()
            .map(|f| parse_column(f))
            .collect::<std::result::Result<_, _>>()
            .map_err(bad)?,
        None => Vec::new(),
    };
    let has_roles = cols.iter().any(|c| c.role != Role::Prop);
    if !has_roles {
        // Headerless, or plain Parquet column names: roles by position.
        let names: Vec<String> = match header {
            Some(h) => h.to_vec(),
            None => vec![String::new(); width],
        };
        match (kind, names.len()) {
            (Kind::Nodes, 1) => {
                cols = vec![Column { role: Role::Id(None), name: names[0].clone(), ty: None, array: false }];
            }
            (Kind::Rels, 2) => {
                cols = vec![
                    Column { role: Role::StartId(None), name: String::new(), ty: None, array: false },
                    Column { role: Role::EndId(None), name: String::new(), ty: None, array: false },
                ];
            }
            (Kind::Nodes, _) => {
                return Err(bad("cannot tell which column is the id; add a header such as id:ID(Label) (a one-column file needs none)".into()))
            }
            (Kind::Rels, _) => {
                return Err(bad("cannot tell the endpoints; add a header such as :START_ID(A),:END_ID(B) (a two-column file needs none)".into()))
            }
        }
    }
    let count = |f: fn(&Role) -> bool| cols.iter().filter(|c| f(&c.role)).count();
    match kind {
        Kind::Nodes if count(|r| matches!(r, Role::Id(_))) != 1 => {
            return Err(bad("a node file needs exactly one :ID column".into()))
        }
        Kind::Rels
            if count(|r| matches!(r, Role::StartId(_))) != 1
                || count(|r| matches!(r, Role::EndId(_))) != 1 =>
        {
            return Err(bad(
                "a relationship file needs one :START_ID and one :END_ID column".into(),
            ))
        }
        _ => {}
    }
    for (i, col) in cols.iter_mut().enumerate() {
        if col.ty.is_none()
            && matches!(
                col.role,
                Role::Prop | Role::Id(_) | Role::StartId(_) | Role::EndId(_)
            )
        {
            col.ty = Some(sample_type(sample, i));
        }
    }
    Ok(cols)
}

fn sample_type(sample: &[Row], idx: usize) -> PropType {
    let strings: Vec<&str> = sample
        .iter()
        .filter_map(|r| match r.cells.get(idx) {
            Some(Cell::Str(s)) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    if strings.is_empty() {
        return sample
            .iter()
            .filter_map(|r| r.cells.get(idx))
            .find_map(Cell::prop_type)
            .unwrap_or(PropType::String);
    }
    infer(strings.into_iter())
}
