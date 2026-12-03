//! The `import` command help page: the shared synopsis plus its flags.

/// The `import` synopsis, shared by its help page and its usage errors.
pub(super) const IMPORT_USAGE: &str = "Usage: relate import --database PATH --nodes TAG=FILE[,FILE...] [--nodes ...] [--relationships TYPE=FILE[,FILE...] ...] [--on-error fail|skip] [--null TEXT] [--graph-type] [--check] [--json] [--pretty] [--max-rows N]";

pub(super) fn import_help() -> String {
    format!(
        "{IMPORT_USAGE}

import builds a NEW store at --database from CSV or Parquet files in one
streaming pass and exits. The store opens with a clean WAL.
  -d, --database PATH     New directory or .rl bundle (required; must not exist)
  --nodes TAG=FILE,...    Node files; TAG is a label (A:B for two); repeatable.
                          FILE is a path (a `*`/`?` glob in the file name), or an
                          http(s) URL (a URL is never a glob); CSV streams,
                          Parquet is spooled first. Presigned S3 URLs work (quote
                          them: `?` and `&`); s3:// is not read
  --relationships TYPE=FILE,...
                          Relationship files; TYPE is the relationship type; repeatable
  --on-error fail|skip    fail (default): stop at the first bad row; skip: record it
                          in the report and continue
  --null TEXT             A CSV cell equal to TEXT is a null (e.g. --null null); an
                          empty cell is always null
  --graph-type            Install a graph type derived from the headers: the id column is
                          the key, every other property typed and optional, one pattern
                          per relationship type; rows are not checked again
  --check                 Validate and report counts and the resolved schema; write nothing
  --json                  One JSON object on stdout (default when stdout is not a terminal)
  --pretty                Indent the JSON
  --max-rows N            List at most N rejected rows (0 = all; agent runs default to 100)
Headers follow neo4j-admin: id:ID(Group), :START_ID(Group), :END_ID(Group),
:LABEL, :TYPE, name:type (string, int, float, boolean, date, localdatetime, datetime;
append [] for an array, `;`-separated; \"emb:vector{{coordinateType:float,dimensions:3}}\" for a vector: byte,
short, int, long, float or double, 1-4096 dimensions, `;`-separated in CSV, a Parquet list is read directly). Parquet dates and timestamps import as
temporal values; spaces around the commas of a file list are ignored. The delimiter and untyped column types are detected. A headerless
one-column node file is the id; a headerless two-column relationship file is
start,end. Each named id column also gets a range index.
Parquet files carry their own column types and names. Plain names (no header
syntax) are mapped with a mapping, in either form, naming the header cell and
the Parquet column it reads (only mapped columns are imported; a type in the
header overrides the file's):
  --nodes 'Tag={{tagId:ID(Tag)=Id; name=TagName; uses=Count}},tags.parquet'
  --nodes Tag=tags_map.csv,tags.parquet     (two rows: header cells, then columns)
Inline entries are `header=COLUMN` separated by `;`; a bare `header` reads the
column of the same name; quote a name with spaces or `; , = }}` as \"a;b\" (\"\"
for a literal quote). The mapping applies to the Parquet files of that group.
Exit codes: 2 usage, 5 target exists, 6 rejected input, 1 runtime.
"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::help::{command_help, HelpScope, HelpTopic};

    #[test]
    fn import_help_lists_the_shared_synopsis_and_its_flags() {
        let help = command_help(HelpTopic::Import);
        crate::help::assert_single_usage(&help, IMPORT_USAGE);
        for present in [
            "--database",
            "--nodes",
            "--relationships",
            "--on-error",
            "--graph-type",
            "--check",
            "--json",
            "--pretty",
            "--max-rows",
            "tags_map.csv,tags.parquet",
            "Presigned S3 URLs work",
            "vector{coordinateType:float,dimensions:3}",
            "uses=Count",
        ] {
            assert!(help.contains(present), "{present:?} missing:\n{help}");
        }
        assert_eq!(
            HelpScope::Command(HelpTopic::Import).hint(),
            "Run 'relate import --help' for more information."
        );
    }
}
