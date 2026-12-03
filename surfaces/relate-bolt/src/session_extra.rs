//! The transaction-scoped request state (ADR-0484 decision 8, ADR-0692,
//! ADR-0742): the BEGIN-carried [`TxSettings`] bundle, the one decode of
//! the BEGIN extra into it, the one per-request resolution RUN reads the
//! bundle through, and the statement arming both handlers hand the
//! engine — split from `session.rs` at the thousand-line rule so the
//! per-extra growth of the transaction settings lands here, not in the
//! wire/state-machine sequence. `session.rs` keeps the sequence; this
//! module owns the values and their decodes.

use crate::fields::{metadata_notifications_failure, NotificationConfig, StatementSettings};
use crate::packstream::Pack;
use crate::session::Session;

/// The transaction-scoped request state a BEGIN carries (ADR-0484
/// decision 8, ADR-0692, ADR-0742): the notifications config the
/// transaction's statements read — the BEGIN keys' overlay over the
/// HELLO config at 5.4, the connection config itself at 4.4, where the
/// keys are ignored — and the per-statement settings pair its statements
/// resolve their budget and access mode from. One bundle so
/// [`Session::begin_tx`] stores one value and [`Session::end_tx`]
/// restores one value: a future transaction-scoped extra joins here
/// instead of a fourth parallel field with its own reset to forget.
///
/// The bundle is read only inside a transaction — `run` reads it through
/// [`Session::effective_request_state`]'s `in_transaction` arm — so the
/// value it holds between transactions is the plain default, never a
/// second copy of the connection's own config.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TxSettings {
    pub(super) notifications: NotificationConfig,
    pub(super) statement: StatementSettings,
}

impl Session {
    /// The version-gated notifications decode BEGIN and RUN share
    /// (ADR-0484 decision 8): at 5.4 the extra map at `fields[index]`'s
    /// notifications keys overlay `base`; at 4.4 the keys are ignored
    /// and the base stands. A value that does not parse is the `Err`,
    /// already shaped for the wire by [`metadata_notifications_failure`]
    /// — the one shaping home — so the caller fails its message with
    /// before anything runs.
    pub(super) fn overlay_notifications(
        &self,
        fields: &[Pack],
        index: usize,
        base: &NotificationConfig,
    ) -> Result<NotificationConfig, String> {
        if !self.dialect.version.speaks_5x() {
            return Ok(base.clone());
        }
        NotificationConfig::parse(fields, index)
            .map_err(|parse_failure| metadata_notifications_failure(&parse_failure))
            .map(|statement| NotificationConfig::overlay(statement, base))
    }

    /// The one decode of the BEGIN extra into the transaction's settings
    /// bundle (ADR-0484 decision 8, ADR-0692, ADR-0742): the
    /// per-statement pair, then the version-gated notifications overlay
    /// over the connection config — the same decode order RUN's extra
    /// follows, and every decode before any application. A failure
    /// returns already shaped for the wire (both halves as the
    /// malformed-request message), so the handler has one failure arm.
    pub(super) fn begin_settings(&self, fields: &[Pack]) -> Result<TxSettings, String> {
        let statement = crate::fields::statement_settings(fields, 0)?;
        let notifications = self.overlay_notifications(fields, 0, &self.notifications)?;
        Ok(TxSettings {
            notifications,
            statement,
        })
    }

    /// The effective per-request state of a RUN (ADR-0484 decision 8,
    /// ADR-0692, ADR-0742): inside a transaction the BEGIN-carried pair —
    /// the notifications config and the statement settings its BEGIN
    /// selected; outside it the connection's own notifications config
    /// with the request's own statement settings. The one resolution both
    /// of `run`'s reads go through (the notifications overlay base and
    /// the statement arming), so the transaction split is encoded once,
    /// on the value that owns it — never a second hand-encoding beside
    /// the bundle.
    pub(super) fn effective_request_state(
        &self,
        run_statement: StatementSettings,
    ) -> (&NotificationConfig, StatementSettings) {
        if self.in_tx() {
            (&self.tx.notifications, self.tx.statement)
        } else {
            (&self.notifications, run_statement)
        }
    }

    /// Arm the statement's budget and access mode on the engine
    /// connection (ADR-0692, ADR-0742): the budget resolved against the
    /// server policy, the mode handed to the plan gate. The one hand-off
    /// site, after every decode and application the handler made.
    pub(super) fn arm_statement(
        &mut self,
        statement: StatementSettings,
        policy: &relate_core::deadline::TimeoutPolicy,
    ) {
        let limit = policy.resolve(statement.timeout);
        self.conn().set_statement_limit(limit);
        self.conn().set_access_mode(statement.access_mode);
    }
}
