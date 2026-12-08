//! Local structural collection bounds, independent of run policy.
use serde_json::Value;

pub(crate) const MAX_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_ITEMS: usize = 65_536;
const MAX_DEPTH: usize = 128;

pub(crate) struct CollectionBudget {
    bytes: usize,
    items: usize,
}

impl Default for CollectionBudget {
    fn default() -> Self {
        Self {
            bytes: MAX_BYTES,
            items: MAX_ITEMS,
        }
    }
}

impl CollectionBudget {
    pub(crate) fn new(bytes: usize, items: usize) -> Self {
        Self { bytes, items }
    }

    pub(crate) fn bytes(&mut self, count: usize) -> Result<(), ()> {
        self.bytes = self.bytes.checked_sub(count).ok_or(())?;
        Ok(())
    }

    pub(crate) fn item(&mut self) -> Result<(), ()> {
        self.items = self.items.checked_sub(1).ok_or(())?;
        Ok(())
    }

    pub(crate) fn value(&mut self, value: &Value) -> Result<(), ()> {
        self.nodes(value, 0)?;
        // Count encoded bytes without allocating another copy of the value.
        serde_json::to_writer(self, value).map_err(|_| ())
    }

    fn nodes(&mut self, value: &Value, depth: usize) -> Result<(), ()> {
        if depth >= MAX_DEPTH {
            return Err(());
        }
        self.item()?;
        match value {
            Value::Array(values) => {
                for value in values {
                    self.nodes(value, depth + 1)?;
                }
            }
            Value::Object(values) => {
                for value in values.values() {
                    self.nodes(value, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl std::io::Write for CollectionBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.bytes(bytes.len())
            .map_err(|_| std::io::Error::other("collection limit"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_limits_and_checked_arithmetic() {
        let mut budget = CollectionBudget { bytes: 5, items: 3 };
        assert!(budget.value(&json!([1, 2])).is_ok());
        assert!(budget.bytes(1).is_err());
        assert!(budget.item().is_err());
        assert!(budget.bytes(usize::MAX).is_err());
    }
}
