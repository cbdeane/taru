//! Cumulative accounting for the canonical, uncompacted run history.
use crate::collection::CollectionBudget;
use crate::error::ProviderError;
use crate::provider::ModelToolCall;

const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;
const MAX_HISTORY_ITEMS: usize = 262_144;

pub(super) struct HistoryBudget(CollectionBudget);

impl HistoryBudget {
    pub(super) fn new(input: &str) -> Result<Self, ProviderError> {
        let mut budget = Self(CollectionBudget::new(MAX_HISTORY_BYTES, MAX_HISTORY_ITEMS));
        budget.message(input)?;
        Ok(budget)
    }

    pub(super) fn message(&mut self, text: &str) -> Result<(), ProviderError> {
        self.0
            .item()
            .map_err(|_| ProviderError::RetainedHistoryLimit)?;
        self.0
            .bytes(text.len())
            .map_err(|_| ProviderError::RetainedHistoryLimit)
    }

    pub(super) fn call(&mut self, call: &ModelToolCall) -> Result<(), ProviderError> {
        // Reserve both the call and result envelopes and the run-wide ID
        // index before executing any tools. The output is charged on arrival.
        for _ in 0..3 {
            self.0
                .item()
                .map_err(|_| ProviderError::RetainedHistoryLimit)?;
            self.0
                .bytes(call.call_id.len())
                .map_err(|_| ProviderError::RetainedHistoryLimit)?;
        }
        self.0
            .bytes(call.name.len())
            .map_err(|_| ProviderError::RetainedHistoryLimit)?;
        self.0
            .value(&call.arguments)
            .map_err(|_| ProviderError::RetainedHistoryLimit)
    }

    pub(super) fn output(&mut self, output: &serde_json::Value) -> Result<(), ProviderError> {
        self.0
            .value(output)
            .map_err(|_| ProviderError::RetainedHistoryLimit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn counts_utf8_json_and_all_retained_call_id_copies() {
        let mut budget = HistoryBudget(CollectionBudget::new(16, 8));
        budget.message("é").unwrap(); // two bytes, one item
        budget
            .call(&ModelToolCall {
                call_id: "id".into(), // six bytes, three entries
                name: "f".into(),
                arguments: json!({}), // two bytes, one node
            })
            .unwrap();
        budget.output(&json!([1])).unwrap(); // three bytes, two nodes
        budget.message("ok").unwrap();
        assert!(matches!(
            budget.message(""),
            Err(ProviderError::RetainedHistoryLimit)
        ));

        let mut budget = HistoryBudget(CollectionBudget::new(1, 10));
        assert!(matches!(
            budget.message("é"),
            Err(ProviderError::RetainedHistoryLimit)
        ));
    }
}
