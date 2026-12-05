use order_report::{model, report};
use std::process::ExitCode;

const USAGE: &str = "usage: order-report [--page N] [--per-page N] [ORDERS_FILE]";

#[derive(Debug, PartialEq)]
struct Options {
    page: usize,
    per_page: usize,
    file: String,
}

fn count_arg(flag: &str, value: Option<String>) -> Result<usize, String> {
    let value = value.ok_or_else(|| format!("{flag} needs a value"))?;
    value
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("{flag} must be a positive integer, got {value:?}"))
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        page: 1,
        per_page: 2,
        file: "data/orders.txt".into(),
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--page" => options.page = count_arg("--page", args.next())?,
            "--per-page" => options.per_page = count_arg("--per-page", args.next())?,
            flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
            _ => options.file = arg,
        }
    }
    Ok(options)
}

fn run() -> Result<String, String> {
    let options = parse_args(std::env::args().skip(1))?;
    let text = std::fs::read_to_string(&options.file)
        .map_err(|e| format!("read {}: {e}", options.file))?;
    let orders = model::parse_orders(&text)?;
    report::render_page(&orders, options.page, options.per_page)
}

fn main() -> ExitCode {
    match run() {
        Ok(page) => {
            print!("{page}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("order-report: {error}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Options, String> {
        parse_args(list.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_flags_and_rejects_bad_values() {
        let options = args(&["--page", "2", "--per-page", "3", "orders.txt"]).unwrap();
        assert_eq!((options.page, options.per_page), (2, 3));
        assert_eq!(options.file, "orders.txt");
        assert_eq!(args(&["--page"]).unwrap_err(), "--page needs a value");
        assert!(args(&["--per-page", "0"]).unwrap_err().contains("positive integer"));
        assert!(args(&["--bogus"]).is_err());
    }
}
