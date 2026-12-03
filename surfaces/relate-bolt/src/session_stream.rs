//! The streamed RUN (ADR-0682): an auto-commit statement runs on a worker
//! that owns the engine connection (`stream.rs`) and delivers bounded
//! batches as PULLs ask for them, so a result of any row count is never
//! held whole. The session holds the connection only between statements:
//! every use of it goes through [`Session::conn`], which takes it back from
//! a live worker first. A child of `session`, so it keeps touching the
//! session's private state.

use std::collections::BTreeMap;
use std::time::Instant;

use relate::Executed;

use crate::results::fails_run;
use crate::stream::{Ending, Finished, StreamBody, StreamHandle, Wait};

use super::session_consume::{write_rows, Consume};
use super::*;

/// What one PULL or DISCARD asks of a streamed result: the request, the
/// mode, the result's running `t_last` and the notifications filter of its
/// ending summary.
pub(super) struct StreamStep<'a> {
    pub(super) request: &'a ConsumeRequest,
    pub(super) mode: Consume,
    pub(super) streamed: &'a mut Duration,
    pub(super) notifications: &'a NotificationConfig,
}

impl Session {
    /// The engine connection. A live streamed result's worker holds it, so
    /// the first use after a RUN stops that statement and takes the
    /// connection back: nothing else can run while a result streams, and a
    /// message that needs the connection ends the result (ADR-0311: an
    /// auto-commit RUN replaces the previous result; RESET, BEGIN and the
    /// transaction verbs drop it).
    pub(super) fn conn(&mut self) -> &mut Connection {
        self.ensure_conn();
        self.conn
            .as_mut()
            .expect("the session owns its connection between statements")
    }

    /// Whether an explicit transaction is open. A session whose connection
    /// is lent to a worker is in auto-commit: only an auto-commit
    /// statement streams.
    pub(super) fn in_tx(&self) -> bool {
        self.conn.as_ref().is_some_and(Connection::in_transaction)
    }

    /// Drop every open result, taking the connection back from a live
    /// worker first so it is never lost with the result.
    pub(super) fn clear_results(&mut self) {
        self.ensure_conn();
        self.results.clear();
    }

    /// Stop a worker and re-seat its connection on the session. A worker
    /// that died on an engine panic took the connection with it; the
    /// session cannot serve another statement, so its thread ends here
    /// (the process and every other connection are unaffected).
    fn take_back(&mut self, handle: StreamHandle) {
        self.conn = Some(handle.abandon().expect(
            "an engine panic on a streamed statement's worker took the session's connection",
        ));
    }

    /// Take the connection back from a live worker if one holds it: the one
    /// lent-connection guard.
    fn ensure_conn(&mut self) {
        if self.conn.is_none() {
            let handle = self
                .results
                .take_stream_handle()
                .expect("a lent connection belongs to one open streamed result");
            self.take_back(handle);
        }
    }

    /// Stage a RUN's statement (ADR-0319): an auto-commit statement outside
    /// a pipelined batch streams; every other statement runs whole.
    /// `Err` is a failure before execution, which fails the RUN.
    pub(super) fn stage<W: Write>(
        &mut self,
        stream: &mut W,
        cypher: &str,
        params: BTreeMap<String, Value>,
        config: &ConnConfig,
        in_transaction: bool,
    ) -> std::io::Result<relate::Result<(Body, RunHeadline)>> {
        if !in_transaction && !self.pipelined {
            return self.stage_streamed(stream, cypher, params, config);
        }
        let staged = match crate::keepalive::run_statement(
            self.conn(),
            stream,
            cypher,
            params,
            config.limits.keep_alive_interval,
        )? {
            Ok(staged) => staged,
            Err(e) => return Ok(Err(e)),
        };
        Ok(into_body(staged, |result| Body::Rows {
            result: Box::new(result),
            cursor: 0,
        }))
    }

    /// Start the worker and wait for what the RUN SUCCESS reports: the
    /// columns and the first batch (whose first row stamps the ADR-0224
    /// column types), or the statement's end — an empty result, or a
    /// failure, classified like the staged path's (ADR-0319).
    fn stage_streamed<W: Write>(
        &mut self,
        stream: &mut W,
        cypher: &str,
        params: BTreeMap<String, Value>,
        config: &ConnConfig,
    ) -> std::io::Result<relate::Result<(Body, RunHeadline)>> {
        crate::stream::require_interval(config.limits.keep_alive_interval)?;
        let started = Instant::now();
        let namespace = self.conn().namespace();
        let mut handle = StreamHandle::start(
            &mut self.conn,
            cypher.to_string(),
            params,
            config.limits.pull_idle_timeout,
        )?;
        match handle.wait(stream, config.limits.keep_alive_interval)? {
            Wait::Batch(rows) => {
                let columns = handle.take_columns();
                // ADR-0224: the first row stamps each column's type, the
                // way a buffered result's header does. A delivered batch is
                // never empty.
                let first = rows.first().expect("a delivered batch is never empty");
                let column_types = (0..columns.len())
                    .map(|i| {
                        let cell = first
                            .get(i)
                            .expect("engine rows are rectangular: one value per column");
                        relate_core::column_type_name(cell).to_string()
                    })
                    .collect();
                let headline = RunHeadline {
                    columns,
                    column_types,
                    t_first: started.elapsed(),
                };
                let body = Body::Stream(Box::new(StreamBody {
                    handle: Some(handle),
                    rows,
                    cursor: 0,
                    namespace,
                    finished: None,
                }));
                Ok(Ok((body, headline)))
            }
            Wait::Done(done) => {
                let Finished { conn, ending } = *done;
                self.conn = Some(conn);
                Ok(match ending {
                    Ending::Completed(result) => match *result {
                        Err(e) => Err(e),
                        Ok(executed) => into_body(executed, |result| {
                            Body::Stream(Box::new(StreamBody {
                                handle: None,
                                rows: Vec::new(),
                                cursor: 0,
                                namespace: result.header.namespace,
                                finished: Some(Box::new(result)),
                            }))
                        }),
                    },
                    // No demand has been due before the first batch, so the
                    // worker cannot stall here; the ending it would carry
                    // is the cancellation.
                    Ending::Stalled => Err(relate::Error::Cancelled),
                })
            }
        }
    }

    /// Dispose of a body the store refused (over the result cap): a live
    /// worker is stopped and its connection taken back.
    pub(super) fn discard_body(&mut self, body: Body) {
        if let Body::Stream(mut stream) = body {
            if let Some(handle) = stream.handle.take() {
                self.take_back(handle);
            }
        }
    }

    /// One PULL or DISCARD over a streamed result (ADR-0682): serve the
    /// batch in hand, fetch the next from the worker while the request
    /// wants more — and once the batch is spent, to learn whether the
    /// result has more, so the page that takes the last row carries the
    /// ending summary exactly as a buffered result's does. DISCARD of the
    /// rest lets the worker finish without delivering rows.
    pub(super) fn consume_stream<W: Write>(
        &mut self,
        stream: &mut W,
        body: &mut StreamBody,
        step: StreamStep<'_>,
        config: &ConnConfig,
    ) -> std::io::Result<Page> {
        let StreamStep {
            request,
            mode,
            streamed,
            notifications,
        } = step;
        let started = Instant::now();
        let codec = ValueCodec::new(self.dialect, body.namespace);
        let served = self.serve(stream, body, request, mode, codec, config);
        // ADR-0309: this step's share of t_last, whatever way it ends.
        *streamed += started.elapsed();
        if let Served::Early(page) = served? {
            return Ok(page);
        }
        match &body.finished {
            Some(result) if body.cursor == body.rows.len() => Ok(Page::Ending(summary::ending(
                result,
                *streamed,
                codec,
                notifications,
            )?)),
            _ => Ok(Page::HasMore),
        }
    }

    /// Write what the request takes of the batch in hand and, while it
    /// wants more, advance the worker to the next batch.
    fn serve<W: Write>(
        &mut self,
        stream: &mut W,
        body: &mut StreamBody,
        request: &ConsumeRequest,
        mode: Consume,
        codec: ValueCodec,
        config: &ConnConfig,
    ) -> std::io::Result<Served> {
        let mut left = ConsumeRequest {
            qid: request.qid,
            cap: request.cap,
        };
        loop {
            let take = left.take(body.rows.len() - body.cursor);
            match write_rows(
                stream,
                mode,
                &body.rows[body.cursor..body.cursor + take],
                codec,
            ) {
                Err(RecordError::Fatal(e)) => return Err(e),
                Err(RecordError::DepthExceeded) => return Ok(Served::Early(Page::DepthExceeded)),
                Ok(()) => {}
            }
            body.cursor += take;
            left.cap = left.cap.map(|cap| cap - take);
            if body.cursor < body.rows.len() || body.handle.is_none() {
                return Ok(Served::Settled);
            }
            let skip = mode == Consume::Discard && left.cap.is_none();
            match self.advance(stream, body, skip, config)? {
                Advance::Batch => {}
                Advance::Ended => return Ok(Served::Settled),
                Advance::Stop(page) => return Ok(Served::Early(page)),
            }
        }
    }

    /// Demand the worker's next batch (or, `skip`, the rest of the
    /// statement) and take what it answers into `body`.
    fn advance<W: Write>(
        &mut self,
        stream: &mut W,
        body: &mut StreamBody,
        skip: bool,
        config: &ConnConfig,
    ) -> std::io::Result<Advance> {
        let handle = body
            .handle
            .as_mut()
            .expect("advance runs only on a live worker");
        if skip {
            handle.skip();
        } else {
            handle.resume();
        }
        match handle.wait(stream, config.limits.keep_alive_interval)? {
            Wait::Batch(rows) => {
                // The cap bounds what one streamed batch retains
                // (ADR-0110): the statement ran on, but the result is
                // never held whole.
                if exceeds_cap(&rows, config.limits.max_result_bytes) {
                    // The result closes with the FAILURE, so the lent
                    // connection comes back first: dropping the live
                    // handle would discard it with the worker.
                    if let Some(handle) = body.handle.take() {
                        self.take_back(handle);
                    }
                    return Ok(Advance::Stop(Page::OverCap));
                }
                body.rows = rows;
                body.cursor = 0;
                Ok(Advance::Batch)
            }
            Wait::Done(done) => {
                body.handle = None;
                let Finished { conn, ending } = *done;
                self.conn = Some(conn);
                match ending {
                    Ending::Stalled => Ok(Advance::Stop(Page::Stalled)),
                    Ending::Completed(result) => match *result {
                        Ok(Executed::Rows(result)) => {
                            body.finished = Some(Box::new(result));
                            body.rows.clear();
                            body.cursor = 0;
                            Ok(Advance::Ended)
                        }
                        Err(e)
                        | Ok(Executed::Failed(relate::ExecutionFailure { error: e, .. })) => {
                            Ok(Advance::Stop(Page::Failed(e)))
                        }
                    },
                }
            }
        }
    }
}

/// How one serve of a streamed result stopped.
enum Served {
    /// The batch in hand (or the result's end) settles the page.
    Settled,
    /// The page is already decided: a failure, over-cap, stall or depth.
    Early(Page),
}

/// What advancing the worker produced.
enum Advance {
    /// The next batch is installed in the body.
    Batch,
    /// The statement ended successfully; the summary is in the body.
    Ended,
    /// The result closes with this page.
    Stop(Page),
}

/// Map an executed statement to its RUN body and headline (ADR-0319): rows
/// become the body `rows` builds, a failure that fails the RUN is the error,
/// and any other failure is a body that answers at its PULL.
fn into_body(
    executed: Executed,
    rows: impl FnOnce(relate::QueryResult) -> Body,
) -> relate::Result<(Body, RunHeadline)> {
    match executed {
        Executed::Rows(result) => {
            let headline = RunHeadline {
                columns: result.header.columns.clone(),
                column_types: result.header.column_types.clone(),
                t_first: result.header.elapsed,
            };
            Ok((rows(result), headline))
        }
        Executed::Failed(failure) if fails_run(&failure.error) => Err(failure.error),
        Executed::Failed(failure) => Ok((
            Body::Failed(failure.error),
            RunHeadline {
                columns: failure.header.columns,
                column_types: failure.header.column_types,
                t_first: failure.header.elapsed,
            },
        )),
    }
}

/// Whether `rows` alone exceed the `--max-result-bytes` cap (`0` disables).
fn exceeds_cap(rows: &[Vec<Value>], limit: u64) -> bool {
    limit != 0 && relate_core::logical_bytes_within(rows.iter().flatten(), limit).is_none()
}
