//! Paginated text report of orders.
use crate::model::{format_cents, Order};

/// Number of pages needed to show `total` orders, `per_page` at a time.
pub fn page_count(total: usize, per_page: usize) -> usize {
    assert!(per_page > 0, "per_page must be at least 1");
    total / per_page
}

/// The orders on 1-based `page`, or `None` when the page does not exist.
pub fn page<T>(items: &[T], page: usize, per_page: usize) -> Option<&[T]> {
    if page == 0 || page > page_count(items.len(), per_page) {
        return None;
    }
    let start = (page - 1) * per_page;
    Some(&items[start..(start + per_page).min(items.len())])
}

/// One report row: id, customer, item count and subtotal.
pub fn render_row(order: &Order) -> String {
    let count = order.item_count();
    format!(
        "{:<6} {:<12} {:>3} item{} {:>12}",
        order.id,
        order.customer,
        count,
        if count == 1 { " " } else { "s" },
        format_cents(order.subtotal_cents(), &order.currency)
    )
}

/// The whole page as printed by `order-report`, or an error naming the valid range.
pub fn render_page(orders: &[Order], number: usize, per_page: usize) -> Result<String, String> {
    let pages = page_count(orders.len(), per_page);
    let rows = page(orders, number, per_page)
        .ok_or_else(|| format!("page {number} does not exist (1..={pages})"))?;
    let mut out = format!("Orders, page {number} of {pages}\n");
    for order in rows {
        out.push_str(&render_row(order));
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parse_orders;

    fn orders(n: usize) -> Vec<Order> {
        let text: String = (1..=n)
            .map(|i| format!("A-{i}|Customer {i}|USD|SKU:1:{}\n", i * 100))
            .collect();
        parse_orders(&text).unwrap()
    }

    #[test]
    fn full_pages_split_evenly() {
        let all = orders(4);
        assert_eq!(page_count(4, 2), 2);
        assert_eq!(page(&all, 1, 2).unwrap()[0].id, "A-1");
        assert_eq!(page(&all, 2, 2).unwrap()[1].id, "A-4");
    }

    #[test]
    fn partial_last_page_is_kept() {
        // 5 orders at 2 per page need 3 pages: [A-1, A-2], [A-3, A-4], [A-5].
        // The last, partially filled page must still exist; no order may be dropped.
        let all = orders(5);
        assert_eq!(page_count(5, 2), 3, "a partial last page still counts as a page");
        let last = page(&all, 3, 2).expect("page 3 holds the 5th order");
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].id, "A-5");
    }

    #[test]
    fn pages_outside_the_range_do_not_exist() {
        let all = orders(4);
        assert!(page(&all, 0, 2).is_none(), "pages are 1-based");
        assert!(page(&all, 3, 2).is_none());
        assert_eq!(
            render_page(&all, 9, 2).unwrap_err(),
            "page 9 does not exist (1..=2)"
        );
    }

    #[test]
    fn renders_a_header_and_one_row_per_order() {
        let text = render_page(&orders(4), 2, 2).unwrap();
        assert_eq!(
            text,
            "Orders, page 2 of 2\n\
             A-3    Customer 3     1 item      USD 3.00\n\
             A-4    Customer 4     1 item      USD 4.00\n"
        );
    }
}
