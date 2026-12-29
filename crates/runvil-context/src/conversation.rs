//! Copy-on-write conversation snapshots and atomic exchange publication.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use runvil_types::{Error, ErrorCode, MessageRole, ToolReply};

use crate::compactors::Plan;
use crate::projection::project_records;
use crate::{InferenceResponse, Projection, Record, Rewrite, SharedItem};

/// A conversation branch. Cloning shares both the record list and its read caches.
#[derive(Clone, Debug, Default)]
pub struct Conversation {
    pub(crate) records: Arc<Vec<Record>>,
    cache: Arc<Cache>,
}

#[derive(Debug, Default)]
struct Cache {
    // The cached projection is detached from its source to avoid a reference cycle.
    projection: OnceLock<Result<Projection, Error>>,
    estimate: OnceLock<u64>,
    plan: Mutex<Option<(Option<u32>, Plan)>>,
    // Preserve completed groups on append, including composed fragments.
    prefix: Option<(usize, Projection)>,
}

/// The conversation changed after the rewrite was planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleRewrite;

impl std::fmt::Display for StaleRewrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("conversation changed during compaction")
    }
}

impl std::error::Error for StaleRewrite {}

impl Conversation {
    /// All records in insertion order, including the local correlation ids.
    #[must_use]
    pub fn records(&self) -> &[Record] {
        &self.records
    }

    /// Appends one record, deferring cross-record tool checks to projection.
    ///
    /// # Errors
    /// A late system instruction leaves the conversation unchanged.
    pub fn push(&mut self, record: Record) -> Result<(), Error> {
        if record.role() == MessageRole::System
            && self
                .records
                .last()
                .is_some_and(|last| last.role() != MessageRole::System)
        {
            return Err(Error::from_text(
                ErrorCode::InvalidValue,
                format!(
                    "messages[{}] is a system message after a non-system message; system messages lead the list",
                    self.records.len() + 1
                ),
            ));
        }
        self.edit().push(record);
        Ok(())
    }

    fn edit(&mut self) -> &mut Vec<Record> {
        if Arc::get_mut(&mut self.cache).is_some() && self.cache.projection.get().is_none() {
            return Arc::make_mut(&mut self.records);
        }
        let prefix = match self.cache.projection.get() {
            Some(Ok(sent)) => Some((self.records.len(), sent.clone())),
            Some(Err(_)) => None,
            None => self.cache.prefix.clone(),
        };
        self.cache = Arc::new(Cache {
            prefix,
            ..Cache::default()
        });
        Arc::make_mut(&mut self.records)
    }

    /// Commits the original model output and one result per client call.
    /// Results can arrive in any order. Final answers take an empty vector.
    ///
    /// # Errors
    /// Invalid, missing, extra or duplicate results consume the supplied vector
    /// but leave the conversation unchanged.
    pub fn append_exchange(
        &mut self,
        response: &InferenceResponse,
        replies: Vec<ToolReply>,
    ) -> Result<(), Error> {
        let ordered = response.ordered_replies(replies)?;
        let result_count = ordered.len();
        let mut aliases = Vec::with_capacity(result_count);
        let mut results = Vec::with_capacity(result_count);
        let mut renamed = false;
        if result_count != 0 {
            let used: HashSet<_> = self
                .records
                .iter()
                .flat_map(Record::local_calls)
                .map(|(id, _)| id)
                .collect();
            for result in ordered {
                let id = result.call_id.as_str();
                let taken = |candidate: &str| {
                    used.contains(candidate) || aliases.iter().any(|previous| previous == candidate)
                };
                let mut alias = id.to_owned();
                let mut suffix = 2_u64;
                while taken(&alias) {
                    alias = format!("{id}_{suffix}");
                    suffix += 1;
                }
                let local = (alias != id).then(|| alias.clone());
                renamed |= local.is_some();
                aliases.push(alias);
                results.push(Record::reply(SharedItem::tool_reply(result), local));
            }
        }
        if !renamed {
            aliases.clear();
        }
        let output = Record::output(response.output().to_vec(), aliases);
        let records = self.edit();
        records.reserve(1 + results.len());
        records.push(output);
        records.extend(results);
        Ok(())
    }

    /// Freezes one validated inference snapshot. Repeated reads share its items.
    ///
    /// # Errors
    /// Rejects invalid fragment groups, duplicate local ids and incomplete exchanges.
    pub fn project(&self) -> Result<Projection, Error> {
        let sent = self
            .cache
            .projection
            .get_or_init(|| {
                project_records(self.records(), self.cache.prefix.as_ref()).map(Projection::from)
            })
            .clone()?;
        Ok(sent.with_source(self.clone()))
    }

    /// Installs the replacement only on the exact snapshot that produced it.
    ///
    /// # Errors
    /// Returns [`StaleRewrite`] without changing a branch edited since planning.
    pub fn apply(&mut self, rewrite: Rewrite) -> Result<(), StaleRewrite> {
        if !Arc::ptr_eq(&self.records, &rewrite.source) {
            return Err(StaleRewrite);
        }
        self.records = rewrite.records;
        self.cache = Arc::default();
        Ok(())
    }

    pub(crate) fn estimate(&self, items: &[SharedItem]) -> u64 {
        *self
            .cache
            .estimate
            .get_or_init(|| crate::estimate_tokens(items))
    }

    pub(crate) fn plan(&self, limit: Option<u32>, build: impl FnOnce() -> Plan) -> Plan {
        let mut slot = self
            .cache
            .plan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached, plan)) = &*slot
            && *cached == limit
        {
            return plan.clone();
        }
        let plan = build();
        *slot = Some((limit, plan.clone()));
        plan
    }
}

#[cfg(test)]
#[path = "conversation-tests.rs"]
mod tests;
