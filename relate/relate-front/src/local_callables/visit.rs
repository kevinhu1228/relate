//! The mutable clause visitor of the local-callable resolver (ADR-0382):
//! walks every clause of a statement, rewriting local procedure calls in
//! place and visiting each expression slot, beside the expression visitor
//! in `rewrite.rs`.

use relate_core::Result;
use relate_parser::{
    CallProcedureClause, Clause, Expr, GraphTypeBody, LocalCallableKind, PageStage, ReturnItem,
};

use super::rewrite::CallEnd;
use super::{validate, Resolver};
use crate::validate::CallSite;

impl Resolver {
    /// The mutable clause visitor of a clause list at call site `site`:
    /// rewrites local procedure calls in place, recurses into nested
    /// statement bodies (fresh frames), and visits every expression slot of
    /// every other clause, splicing in the clauses a rewritten call is
    /// replaced by.
    pub(super) fn visit_clauses(
        &mut self,
        clauses: &mut Vec<Clause>,
        site: CallSite,
    ) -> Result<()> {
        // The call-site rules (missing parentheses, a query ending in
        // `CALL … YIELD`, `YIELD *` in-query) are judged on the written
        // call site: once the rewrite below replaces a local procedure call
        // with a subquery, the validators downstream see a `CALL { … }` and
        // can no longer reject the shape. Registered procedures keep the
        // validators' own pass.
        if clauses.iter().any(|clause| {
            matches!(clause, Clause::CallProcedure(call)
                if self.frame_callable(LocalCallableKind::Procedure, &call.procedure).is_some())
        }) {
            validate::validate_local_call_sites(clauses, site)?;
        }
        let last = clauses.len().saturating_sub(1);
        for (index, mut clause) in std::mem::take(clauses).into_iter().enumerate() {
            // The final clause of a body's last stage ends that body: a
            // call there is a unit subquery whose yielded names stay inside
            // it (the call-site validator has already refused every shape
            // but the lone call).
            let end = if site == CallSite::Body && index == last {
                CallEnd::EndsBody
            } else {
                CallEnd::Continues
            };
            match self.visit_clause(&mut clause, site, end)? {
                Some(replacement) => clauses.extend(replacement),
                None => clauses.push(clause),
            }
        }
        Ok(())
    }

    /// Visits a `CALL proc(...)` call's expression slots and, when `proc` is
    /// a visible local procedure, returns the clauses that replace the call
    /// (`rewrite_procedure_call`); a registered procedure returns `None`.
    fn rewrite_call(
        &mut self,
        call: &mut CallProcedureClause,
        site: CallSite,
        end: CallEnd,
    ) -> Result<Option<Vec<Clause>>> {
        for arg in &mut call.args {
            self.visit_expr(arg)?;
        }
        // CALL ... WHERE (CIP-225): the post-call filter is an
        // expression slot the rewrite must reach too.
        if let Some(where_expr) = &mut call.where_expr {
            self.visit_expr(where_expr)?;
        }
        let Some(callable) = self.lookup(LocalCallableKind::Procedure, &call.procedure)? else {
            return Ok(None);
        };
        self.rewrite_procedure_call(
            &callable.name,
            &callable.params,
            &callable.body,
            call,
            site,
            end,
        )
        .map(Some)
    }

    /// Visits one clause at call site `site`: a local procedure call is
    /// rewritten and its replacement clauses returned; every other clause
    /// is visited in place (`None`).
    fn visit_clause(
        &mut self,
        clause: &mut Clause,
        site: CallSite,
        end: CallEnd,
    ) -> Result<Option<Vec<Clause>>> {
        let visited = match clause {
            Clause::Match(match_clause) => {
                for path in &mut match_clause.pattern {
                    self.visit_pattern(path)?;
                }
                if let Some(where_expr) = &mut match_clause.where_expr {
                    self.visit_expr(where_expr)?;
                }
                if let Some(search) = &mut match_clause.search {
                    self.visit_search_spec(&mut search.spec)?;
                }
                Ok(())
            }
            Clause::Create(create) => {
                for path in &mut create.pattern {
                    self.visit_pattern(path)?;
                }
                Ok(())
            }
            Clause::Merge(merge) => {
                self.visit_pattern(&mut merge.pattern)?;
                self.visit_set_items(&mut merge.on_create)?;
                self.visit_set_items(&mut merge.on_match)
            }
            Clause::Delete(delete) => {
                for expr in &mut delete.expressions {
                    self.visit_expr(expr)?;
                }
                Ok(())
            }
            Clause::Set(set) => self.visit_set_items(&mut set.items),
            Clause::Remove(remove) => {
                for item in &mut remove.items {
                    if let Some(property) = &mut item.property {
                        self.visit_expr(&mut property.expr)?;
                        if let Some(key) = &mut property.key_expr {
                            self.visit_expr(key)?;
                        }
                    }
                    // Dynamic-label atoms (CIP-162): a local-call
                    // invocation in a REMOVE label expression is a call
                    // site like any other slot.
                    for label in &mut item.labels {
                        self.visit_label_expr(label)?;
                    }
                }
                Ok(())
            }
            Clause::Return(ret) => self.visit_projection(
                &mut ret.items,
                &mut ret.order_by,
                &mut ret.skip,
                &mut ret.limit,
                ret.group_by.as_mut(),
            ),
            Clause::With(with) => {
                self.visit_projection(
                    &mut with.items,
                    &mut with.order_by,
                    &mut with.skip,
                    &mut with.limit,
                    with.group_by.as_mut(),
                )?;
                // The WITH's own WHERE slot, visited at its own arm (the
                // RETURN arm has none -- no mode parameter to fake).
                if let Some(where_expr) = &mut with.where_expr {
                    self.visit_expr(where_expr)?;
                }
                Ok(())
            }
            Clause::Unwind(unwind) => self.visit_expr(&mut unwind.expr),
            Clause::CreateIndex(create_index) => {
                self.visit_option_values(&mut create_index.options)
            }
            Clause::DropIndex(_) | Clause::DropConstraint(_) | Clause::AlterDatabase(_) => Ok(()),
            Clause::CreateConstraint(constraint) => {
                self.visit_option_values(&mut constraint.options)
            }
            Clause::Foreach(foreach) => {
                self.visit_expr(&mut foreach.list_expr)?;
                // A FOREACH body shares the enclosing scope: it is a bare
                // clause list (it cannot carry a definition block), so the
                // same frame -- just the clauses.
                self.visit_clauses(&mut foreach.clauses, CallSite::Body)
            }
            Clause::LoadCSV(load) => self.visit_expr(&mut load.source),
            Clause::CallSubquery(call) => {
                if call.in_transactions.is_some() {
                    self.has_in_transactions = true;
                }
                self.resolve_statement(&mut call.statement, CallSite::Body)
            }
            Clause::CallProcedure(call) => return self.rewrite_call(call, site, end),
            Clause::ShowFunctions(show) => {
                self.visit_show_tail(&mut show.where_expr, &mut show.stages)
            }
            Clause::ShowConstraints(show) => {
                self.visit_show_tail(&mut show.where_expr, &mut show.stages)
            }
            Clause::ShowIndexes(show) => {
                self.visit_show_tail(&mut show.where_expr, &mut show.stages)
            }
            Clause::ShowDatabases(show) => {
                self.visit_show_tail(&mut show.where_expr, &mut show.stages)
            }
            Clause::ShowRoles(show) => self.visit_show_tail(&mut show.where_expr, &mut show.stages),
            Clause::ShowServers(show) => {
                self.visit_show_tail(&mut show.where_expr, &mut show.stages)
            }
            Clause::ShowUsers(show) => self.visit_show_tail(&mut show.where_expr, &mut show.stages),
            Clause::ShowProcedures(show) => {
                self.visit_show_tail(&mut show.where_expr, &mut show.stages)
            }
            Clause::ShowSettings(show) => {
                if let Some(names) = &mut show.names {
                    self.visit_expr(names)?;
                }
                self.visit_show_tail(&mut show.where_expr, &mut show.stages)
            }
            Clause::ShowTransactions(show) => {
                for id in &mut show.ids {
                    self.visit_expr(id)?;
                }
                self.visit_show_tail(&mut show.where_expr, &mut show.stages)
            }
            Clause::TerminateTransactions(terminate) => {
                for id in &mut terminate.ids {
                    self.visit_expr(id)?;
                }
                Ok(())
            }
            Clause::Use(use_clause) => self.visit_expr(&mut use_clause.graph_expr),
            Clause::Finish => Ok(()),
            Clause::StandaloneOrderBy(order_by) => self.visit_stages(&mut order_by.stages),
            Clause::Conditional(conditional) => {
                for branch in &mut conditional.branches {
                    self.visit_expr(&mut branch.predicate)?;
                    self.resolve_statement(&mut branch.body, CallSite::Body)?;
                }
                if let Some(else_body) = &mut conditional.else_body {
                    self.resolve_statement(else_body, CallSite::Body)?;
                }
                Ok(())
            }
            Clause::ShowGraphType(_) => Ok(()),
            Clause::ShowCurrentGraphType(show) => {
                self.visit_opt_expr(&mut show.where_expr)?;
                self.visit_stages(&mut show.stages)
            }
            Clause::AlterCurrentGraphType(alter) => {
                if let relate_parser::AlterCurrentGraphTypeTarget::Body(body) = &mut alter.target {
                    self.visit_graph_type_body(body)?;
                }
                Ok(())
            }
            Clause::CreateGraphType(create) => self.visit_graph_type_body(&mut create.body),
        };
        visited.map(|()| None)
    }

    /// An optional expression slot (`WHERE` on a SHOW clause): the visit
    /// result propagates -- a rewrite error in a SHOW's WHERE is an
    /// authored local-callable error like anywhere else.
    fn visit_opt_expr(&mut self, expr: &mut Option<Expr>) -> Result<()> {
        if let Some(expr) = expr {
            self.visit_expr(expr)?;
        }
        Ok(())
    }

    /// Visit every `OPTIONS { key: value }` expression — the one rewrite
    /// site all schema-DDL clauses share, so a newly added OPTIONS-bearing
    /// clause cannot silently miss the local-callable rewrite.
    fn visit_option_values(&mut self, options: &mut relate_parser::OptionsForm) -> Result<()> {
        if let Some(entries) = options.literal_mut() {
            for (_, value) in entries {
                self.visit_expr(value)?;
            }
        }
        Ok(())
    }

    /// The tail every SHOW clause shares: its own `WHERE` and its YIELD
    /// paging sub-grammar. One method so a new SHOW arm cannot forget the
    /// stages (a local-callable in `ORDER BY`/`SKIP`/`LIMIT` would otherwise
    /// stay unrewritten); arms with extra slots (a name list, id list) visit
    /// those first, then call this.
    fn visit_show_tail(
        &mut self,
        where_expr: &mut Option<Expr>,
        stages: &mut [PageStage],
    ) -> Result<()> {
        self.visit_opt_expr(where_expr)?;
        self.visit_stages(stages)
    }

    fn visit_stages(&mut self, stages: &mut [PageStage]) -> Result<()> {
        for stage in stages {
            match stage {
                PageStage::OrderBy(items) => {
                    for item in items {
                        self.visit_expr(&mut item.expr)?;
                    }
                }
                PageStage::Skip(expr) | PageStage::Limit(expr) => {
                    self.visit_expr(expr)?;
                }
            }
        }
        Ok(())
    }

    fn visit_graph_type_body(&mut self, body: &mut GraphTypeBody) -> Result<()> {
        // Only constraint `OPTIONS {key: value}` entries carry
        // expressions in a graph-type body; property types are types.
        for constraint in &mut body.constraints {
            self.visit_option_values(&mut constraint.options)?;
        }
        Ok(())
    }

    fn visit_set_items(&mut self, items: &mut [relate_parser::SetItem]) -> Result<()> {
        for item in items {
            if let Some(property) = &mut item.property {
                self.visit_expr(&mut property.expr)?;
                if let Some(key) = &mut property.key_expr {
                    self.visit_expr(key)?;
                }
            }
            if let Some(value) = &mut item.value {
                self.visit_expr(value)?;
            }
            if let Some((expr, _)) = &mut item.labels_function {
                self.visit_expr(expr)?;
            }
            for label in &mut item.labels {
                self.visit_label_expr(label)?;
            }
        }
        Ok(())
    }

    /// WITH/RETURN projection slots: items, ORDER BY, SKIP/LIMIT, and the
    /// WITH's WHERE.
    fn visit_projection(
        &mut self,
        items: &mut [ReturnItem],
        order_by: &mut [relate_parser::OrderByItem],
        skip: &mut Option<Expr>,
        limit: &mut Option<Expr>,
        group_by: Option<&mut relate_parser::GroupBySpec>,
    ) -> Result<()> {
        for item in items {
            self.visit_expr(&mut item.expr)?;
        }
        for item in order_by {
            self.visit_expr(&mut item.expr)?;
        }
        // GROUP BY keys are expression slots (`All` and `Empty` carry
        // none).
        if let Some(relate_parser::GroupBySpec::Keys(keys)) = group_by {
            for key in keys.iter_mut() {
                self.visit_expr(key)?;
            }
        }
        for slot in [skip, limit] {
            if let Some(expr) = slot.as_mut() {
                self.visit_expr(expr)?;
            }
        }
        Ok(())
    }
}
