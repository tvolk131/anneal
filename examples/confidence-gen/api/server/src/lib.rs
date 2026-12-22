//! The orders service. `contract()` is the single source of truth for the
//! HTTP surface; `openapi_json()` renders it with a stable key order so an
//! implementation-only change exports byte-identical OpenAPI.

pub mod contract;

use contract::Order;

/// Implementation detail: never part of the exported contract.
const DEFAULT_QUANTITY: i64 = 1;

/// A tiny in-memory store standing in for the real handlers.
#[derive(Default)]
pub struct Orders {
    items: Vec<Order>,
}

impl Orders {
    pub fn list(&self) -> &[Order] {
        &self.items
    }

    pub fn create(&mut self, sku: &str, quantity: Option<i64>) -> &Order {
        let id = self.items.len() as i64 + 1;
        self.items.push(Order {
            id,
            sku: sku.to_owned(),
            quantity: quantity.unwrap_or(DEFAULT_QUANTITY),
        });
        self.items.last().expect("just pushed")
    }

    pub fn get(&self, id: i64) -> Option<&Order> {
        self.items.iter().find(|order| order.id == id)
    }
}

pub fn openapi_json() -> String {
    contract::render(&contract::contract())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_assigns_ids_and_default_quantity() {
        let mut orders = Orders::default();
        assert_eq!(orders.create("tea", None).quantity, DEFAULT_QUANTITY);
        assert_eq!(orders.create("milk", Some(3)).id, 2);
        assert_eq!(orders.get(2).map(|o| o.sku.as_str()), Some("milk"));
    }

    #[test]
    fn openapi_is_stable() {
        assert_eq!(openapi_json(), openapi_json());
        assert!(openapi_json().starts_with("{\n  \"openapi\": \"3.1.0\""));
    }
}
