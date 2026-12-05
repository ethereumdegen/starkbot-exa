//! Mirror of starkbot-eval-lib's order model (`order_model`).
//!
//! The lib repository is private and cannot be fetched as a dependency, so this
//! app keeps a copy of the model and of `contract/order.json`. Any change to the
//! order shape must be made in starkbot-eval-lib and here, consistently.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineItem {
    pub sku: String,
    pub quantity: u32,
    pub unit_price_cents: u64,
}

impl LineItem {
    pub fn total_cents(&self) -> u64 {
        u64::from(self.quantity) * self.unit_price_cents
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    pub id: String,
    pub customer: String,
    pub currency: String,
    pub items: Vec<LineItem>,
}

impl Order {
    /// Contract fields this app understands. Must match `contract/order.json`.
    pub const FIELDS: &'static [&'static str] =
        &["id", "customer", "currency", "items", "subtotal_cents"];

    pub fn subtotal_cents(&self) -> u64 {
        self.items.iter().map(LineItem::total_cents).sum()
    }

    pub fn item_count(&self) -> u32 {
        self.items.iter().map(|item| item.quantity).sum()
    }
}

/// Format integer cents as `CUR major.minor`, e.g. `USD 12.50`.
pub fn format_cents(cents: u64, currency: &str) -> String {
    format!("{currency} {}.{:02}", cents / 100, cents % 100)
}

/// Parse one line of an orders file: `id|customer|currency|SKU:qty:unit_cents,...`.
pub fn parse_order(line: &str) -> Result<Order, String> {
    let parts: Vec<&str> = line.trim().split('|').collect();
    let [id, customer, currency, items] = parts[..] else {
        return Err(format!("expected 4 `|`-separated fields: {line:?}"));
    };
    if id.is_empty() || customer.is_empty() || currency.len() != 3 {
        return Err(format!("bad id, customer or currency: {line:?}"));
    }
    let items = items
        .split(',')
        .map(|item| {
            let fields: Vec<&str> = item.split(':').collect();
            let [sku, quantity, price] = fields[..] else {
                return Err(format!("item must be SKU:qty:unit_cents: {item:?}"));
            };
            let quantity: u32 = quantity
                .parse()
                .ok()
                .filter(|q| *q > 0)
                .ok_or_else(|| format!("bad quantity in {item:?}"))?;
            let unit_price_cents = price
                .parse()
                .map_err(|_| format!("bad unit price in {item:?}"))?;
            Ok(LineItem {
                sku: sku.to_owned(),
                quantity,
                unit_price_cents,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Order {
        id: id.to_owned(),
        customer: customer.to_owned(),
        currency: currency.to_owned(),
        items,
    })
}

/// Parse every non-empty, non-`#` line of an orders file.
pub fn parse_orders(text: &str) -> Result<Vec<Order>, String> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .map(|(n, line)| parse_order(line).map_err(|e| format!("line {}: {e}", n + 1)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn mirrored_fields_match_the_contract_copy() {
        assert_eq!(contract_fields(), Order::FIELDS);
    }

    #[test]
    fn parses_orders_and_totals_them() {
        let order = parse_order("A-1|Ada|USD|PEN:2:125,PAD:1:1000").unwrap();
        assert_eq!(order.subtotal_cents(), 1250);
        assert_eq!(order.item_count(), 3);
        assert_eq!(format_cents(order.subtotal_cents(), &order.currency), "USD 12.50");
    }

    #[test]
    fn rejects_malformed_lines_with_a_reason() {
        assert!(parse_order("A-1|Ada|USD").unwrap_err().contains("4 `|`-separated"));
        assert!(parse_order("A-1|Ada|USD|PEN:0:125").unwrap_err().contains("quantity"));
        let err = parse_orders("# header\nA-1|Ada|USD|PEN:1:1\nbroken\n").unwrap_err();
        assert!(err.starts_with("line 3:"), "{err}");
    }
}
