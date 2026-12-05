//! Order model for the starkbot eval fixtures.
//!
//! `Order::to_json` is the wire format described by `contract/order.json`.
//! starkbot-eval-app mirrors this model and keeps a copy of that contract, so a
//! change to the order shape must land in both repositories.

/// One product line of an order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineItem {
    pub sku: String,
    pub quantity: u32,
    pub unit_price_cents: u64,
}

impl LineItem {
    pub fn new(sku: &str, quantity: u32, unit_price_cents: u64) -> Self {
        Self {
            sku: sku.to_owned(),
            quantity,
            unit_price_cents,
        }
    }

    pub fn total_cents(&self) -> u64 {
        u64::from(self.quantity) * self.unit_price_cents
    }
}

/// A customer order. Amounts are integer cents in `currency`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    pub id: String,
    pub customer: String,
    pub currency: String,
    pub items: Vec<LineItem>,
}

impl Order {
    /// Top-level keys of `to_json`, in output order. Must match `contract/order.json`.
    pub const FIELDS: &'static [&'static str] =
        &["id", "customer", "currency", "items", "subtotal_cents"];

    pub fn subtotal_cents(&self) -> u64 {
        self.items.iter().map(LineItem::total_cents).sum()
    }

    /// Serialize to the contract's JSON shape (compact, keys in `FIELDS` order).
    pub fn to_json(&self) -> String {
        let items: Vec<String> = self
            .items
            .iter()
            .map(|item| {
                format!(
                    "{{\"sku\":{},\"quantity\":{},\"unit_price_cents\":{}}}",
                    json_string(&item.sku),
                    item.quantity,
                    item.unit_price_cents
                )
            })
            .collect();
        format!(
            "{{\"id\":{},\"customer\":{},\"currency\":{},\"items\":[{}],\"subtotal_cents\":{}}}",
            json_string(&self.id),
            json_string(&self.customer),
            json_string(&self.currency),
            items.join(","),
            self.subtotal_cents()
        )
    }

    /// One-line human summary, e.g. `A-1 Ada: 3 items, USD 12.50`.
    pub fn summary(&self) -> String {
        let count: u32 = self.items.iter().map(|item| item.quantity).sum();
        format!(
            "{} {}: {} item{}, {}",
            self.id,
            self.customer,
            count,
            if count == 1 { "" } else { "s" },
            format_cents(self.subtotal_cents(), &self.currency)
        )
    }
}

/// Format integer cents as `CUR major.minor`, e.g. `format_cents(1250, "USD")` is `USD 12.50`.
pub fn format_cents(cents: u64, currency: &str) -> String {
    format!("{currency} {}.{:02}", cents / 100, cents % 100)
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Order {
        Order {
            id: "A-1".into(),
            customer: "Ada \"The Countess\"".into(),
            currency: "USD".into(),
            items: vec![LineItem::new("PEN", 2, 125), LineItem::new("PAD", 1, 1000)],
        }
    }

    /// Top-level keys of the `"fields"` object in contract/order.json.
    fn contract_fields() -> Vec<String> {
        let contract = include_str!("../contract/order.json");
        let start = contract.find("\"fields\": {").expect("contract has fields") + 11;
        let body = &contract[start..start + contract[start..].find('}').expect("fields closes")];
        body.lines()
            .filter_map(|line| line.trim().strip_prefix('"'))
            .filter_map(|line| line.split_once('"').map(|(key, _)| key.to_owned()))
            .collect()
    }

    #[test]
    fn subtotal_sums_quantity_times_unit_price() {
        assert_eq!(sample().subtotal_cents(), 1250);
    }

    #[test]
    fn json_matches_the_contract_and_escapes_strings() {
        assert_eq!(
            sample().to_json(),
            r#"{"id":"A-1","customer":"Ada \"The Countess\"","currency":"USD","items":[{"sku":"PEN","quantity":2,"unit_price_cents":125},{"sku":"PAD","quantity":1,"unit_price_cents":1000}],"subtotal_cents":1250}"#
        );
    }

    #[test]
    fn fields_constant_matches_contract_file() {
        assert_eq!(contract_fields(), Order::FIELDS);
        let json = sample().to_json();
        for field in Order::FIELDS {
            assert!(json.contains(&format!("\"{field}\":")), "to_json lacks {field}");
        }
    }

    #[test]
    fn formats_cents_with_two_decimals() {
        assert_eq!(format_cents(1250, "USD"), "USD 12.50");
        assert_eq!(format_cents(5, "EUR"), "EUR 0.05");
        assert_eq!(sample().summary(), "A-1 Ada \"The Countess\": 3 items, USD 12.50");
    }
}
