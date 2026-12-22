//! A line-oriented stand-in for the HTTP server: `create <sku> [qty]`,
//! `get <id>` or `list` on stdin, one JSON response per line on stdout.
use std::io::BufRead;

use orders_server::Orders;

fn main() {
    let mut orders = Orders::default();
    for line in std::io::stdin().lock().lines() {
        let line = line.expect("stdin");
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["create", sku, rest @ ..] => {
                let quantity = rest.first().and_then(|q| q.parse().ok());
                let order = orders.create(sku, quantity);
                println!(
                    "{{\"id\":{},\"sku\":{:?},\"quantity\":{}}}",
                    order.id, order.sku, order.quantity
                );
            }
            ["get", id] => match id.parse().ok().and_then(|id| orders.get(id)) {
                Some(o) => println!(
                    "{{\"id\":{},\"sku\":{:?},\"quantity\":{}}}",
                    o.id, o.sku, o.quantity
                ),
                None => println!("{{\"error\":\"not found\"}}"),
            },
            ["list"] => println!("{}", orders.list().len()),
            _ => println!("{{\"error\":\"unknown command\"}}"),
        }
    }
}
