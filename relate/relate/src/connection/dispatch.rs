//! Statement dispatch (ADR-0248, ADR-0344/0345 phase 2).
//!
//! Arm routing and per-arm execution live here; the attempt and retry leg
//! lives in `attempt.rs`, the outcome vocabulary in `outcome.rs`, admission in
//! `admission.rs`, the cache in `cache.rs`, and `Connection`'s lifecycle in
//! the parent module.

use std::cell::RefCell;
use std::collections::BTreeMap;

use web_time::Instant;

use relate_core::ListedNamespace;
use relate_executor::{
    execute_read_at, execute_read_streaming_at, ExecGraph, ExecRequest, Graph, PlanMetricsSink,
    ReadAdmission, WriteScratch,
};

use super::admission::AdmittedFacts;
use super::attempt::RetryHost;
use super::cache::CacheUse;
use super::outcome::{ArmOutput, ArmRun, Executed, QueryOutcome};
use super::render::RenderFacts;
use super::txn::{OpenTxn, TxnRun};
use super::Connection;
use crate::commit::commit_write;
use crate::phase_timing::TimingStamp;
use crate::plan_coherence::Coherent;
use crate::procedures::plan_mutates_store;
use crate::{CancelToken, QueryResult, Result, Value};

impl Connection {
    /// Build the [`ExecRequest`] shared across auto-commit write, snapshot
    /// read, and explicit-transaction execution arms.
    pub(super) fn exec_request<'a>(
        &'a self,
        plan: &'a relate_planner::LogicalPlan,
        params: &'a BTreeMap<String, Value>,
        cypher: &'a str,
        profile_metrics: Option<&'a dyn PlanMetricsSink>,
    ) -> ExecRequest<'a> {
        ExecRequest {
            plan,
            params,
            query_text: cypher,
            principal: self.principal.as_deref(),
            batch_commit: None,
            plan_metrics: profile_metrics,
        }
    }
    /// The query body, run on the connection's worker thread (ADR-0259).
    pub(super) fn run_query(
        &mut self,
        cypher: &str,
        params: BTreeMap<String, Value>,
        token: &CancelToken,
        stream: Option<&mut super::stream::ConsumerStream<'_>>,
    ) -> QueryOutcome {
        let admission = match self.admit_statement(cypher, &params, CacheUse::Query, Instant::now())
        {
            Ok(admission) => admission,
            Err(e) => return QueryOutcome::not_admitted(Err(e)),
        };
        self.run_admitted(
            admission,
            cypher,
            &params,
            token,
            RetryHost::ThisThread,
            stream,
        )
    }

    /// The normal statement dispatch: explicit-transaction overlay,
    /// auto-commit write, or snapshot read — routed by the statement's
    /// target namespace (ADR-0116 §3, §4, §10; ADR-0117 §2).
    pub(super) fn dispatch(
        &mut self,
        facts: &AdmittedFacts,
        params: &BTreeMap<String, Value>,
        cypher: &str,
        token: &CancelToken,
        profile_metrics: Option<&dyn PlanMetricsSink>,
        stream: Option<&mut relate_executor::StreamSink<'_>>,
    ) -> Coherent<QueryOutcome> {
        let execute_started = Instant::now();
        let parse_plan_ns =
            crate::commit_timing::elapsed_nanos(facts.timing_on.then_some(facts.started));
        let logical = facts.plan.logical.as_ref();
        let arm = if let Err(e) = self.run_checkpoint_call(facts.stamp.calls_checkpoint) {
            ArmRun::NotAdmitted(Err(e))
        } else if let Some(txn) = self.txn.as_ref() {
            self.txn_arm(txn, facts, params, cypher, token, profile_metrics)
        } else if self.auto_commit_write(facts.stamp.write_route) {
            let request = self.exec_request(logical, params, cypher, profile_metrics);
            match commit_write(&self.inner, &request, &facts.plan, parse_plan_ns, token) {
                Ok(Coherent::Ready((result, seq))) => {
                    ArmRun::NotAdmitted(Ok(ArmOutput::committed((result, seq))))
                }
                Ok(Coherent::StalePlan) => return Coherent::StalePlan,
                Err(e) => ArmRun::NotAdmitted(Err(e)),
            }
        } else {
            match self.query_read(facts, params, cypher, token, profile_metrics, stream) {
                Coherent::Ready(arm) => arm,
                Coherent::StalePlan => return Coherent::StalePlan,
            }
        };
        let (result, admitted) = match arm {
            ArmRun::Refused(e) => return Coherent::Ready(QueryOutcome::not_admitted(Err(e))),
            ArmRun::Admitted(result) => (result, true),
            ArmRun::NotAdmitted(result) => (result, false),
        };
        let serve_key_statistics = result.is_ok();
        let result_gen_started = Instant::now();
        let stamp_tail = || {
            let tail = Instant::now();
            TimingStamp::stamped(
                facts.started,
                crate::phase_timing::DispatchWindows {
                    execute: tail.duration_since(execute_started),
                    result_generation: tail.duration_since(result_gen_started),
                },
                facts.timing,
            )
        };
        let result = Ok(match result {
            Ok(ArmOutput {
                result,
                commit_sequence,
            }) => Executed::Rows(
                QueryResult::from_exec(
                    result,
                    facts.stamp.namespace.into(),
                    facts.stamp.qtype,
                    stamp_tail,
                )
                .with_commit_sequence(commit_sequence),
            ),
            Err(error) => Executed::staging_failure(logical, facts.stamp, stamp_tail, error),
        });
        if serve_key_statistics {
            self.serve_key_statistics(token);
        }
        Coherent::Ready(QueryOutcome { result, admitted })
    }

    fn run_checkpoint_call(&self, calls_checkpoint: bool) -> Result<()> {
        if calls_checkpoint {
            crate::checkpoint::explicit(&self.inner)?;
        }
        Ok(())
    }

    fn query_read(
        &self,
        facts: &AdmittedFacts,
        params: &BTreeMap<String, Value>,
        cypher: &str,
        token: &CancelToken,
        profile_metrics: Option<&dyn PlanMetricsSink>,
        stream: Option<&mut relate_executor::StreamSink<'_>>,
    ) -> Coherent<ArmRun> {
        let (admin, namespace) = (facts.admin, facts.stamp.namespace);
        let (target, ontology_document, pin, schema) = match self
            .inner
            .acquire_coherent_pin(&facts.plan, |_| self.dispatch_target(admin, namespace))
        {
            Ok(Coherent::Ready(crate::shared::Pinned {
                guard: _read,
                target,
                pin,
            })) => {
                let ontology_document = self.inner.ontology.get();
                let schema = target.schema_snapshot();
                (target, ontology_document, pin, schema)
            }
            Ok(Coherent::StalePlan) => return Coherent::StalePlan,
            Err(e) => return Coherent::Ready(ArmRun::Refused(e)),
        };
        #[cfg(test)]
        self.inner.pause_admitted_read();
        let admission = ReadAdmission {
            graph: target,
            snapshot_ts: pin.ts(),
            schema: &schema,
            request: self.exec_request(
                facts.plan.logical.as_ref(),
                params,
                cypher,
                profile_metrics,
            ),
            cancel: Some(token),
            ontology_document: ontology_document.as_deref(),
        };
        let result = match stream {
            Some(stream) => execute_read_streaming_at(&admission, stream),
            None => execute_read_at(&admission),
        };
        Coherent::Ready(ArmRun::Admitted(result.map(ArmOutput::read)))
    }

    fn txn_arm(
        &self,
        txn: &OpenTxn,
        facts: &AdmittedFacts,
        params: &BTreeMap<String, Value>,
        cypher: &str,
        token: &CancelToken,
        profile_metrics: Option<&dyn PlanMetricsSink>,
    ) -> ArmRun {
        let logical = facts.plan.logical.as_ref();
        let shared = &self.inner;
        if plan_mutates_store(logical) {
            if let Err(e) = crate::ensure_writable(shared) {
                return ArmRun::Refused(e);
            }
        }
        let (target, schema) = match shared.read_guard() {
            Ok(_read) => {
                let target = self.dispatch_target(facts.admin, facts.stamp.namespace);
                (target, target.schema_snapshot())
            }
            Err(e) => return ArmRun::Refused(e),
        };
        #[cfg(test)]
        shared.pause_admitted_read();
        // The transaction's `begin` snapshot pin keeps `target` (the installed
        // graph) alive past `_read`'s drop (ADR-0137).
        ArmRun::Admitted(
            self.query_in_txn(
                TxnRun {
                    txn,
                    target,
                    schema: &schema,
                    mix_class: facts.stamp.mix_class,
                    profile_metrics,
                },
                logical,
                params,
                cypher,
                token,
            )
            .map(ArmOutput::read),
        )
    }

    pub(super) fn statement_view<'a>(
        target: &'a Graph,
        scratch: Option<&'a RefCell<WriteScratch>>,
    ) -> ExecGraph<'a> {
        match scratch {
            Some(scratch) if target.namespace().is_writable() => ExecGraph::write(target, scratch),
            _ => ExecGraph::read_at(target, target.commit_ts()),
        }
    }

    pub(super) fn notification_view<'a>(
        &'a self,
        _read: &'a crate::shared::ReadGuard<'_>,
        facts: &RenderFacts<'_>,
    ) -> ExecGraph<'a> {
        let target = self.dispatch_target(facts.admin, facts.namespace);
        Self::statement_view(target, self.txn.as_ref().map(|txn| &txn.scratch))
    }

    fn dispatch_target(
        &self,
        admin: bool,
        namespace: ListedNamespace,
    ) -> &crate::engines::LiveQuery {
        match (admin, namespace) {
            (true, _) | (false, ListedNamespace::Neo4j) => &self.inner.graph,
            (false, ListedNamespace::System) => &self.inner.system,
        }
    }
}
