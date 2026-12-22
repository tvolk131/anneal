"""Hand-written Python client for the orders service."""

CALLS = [("get", "/orders/{order_id}"), ("get", "/orders"), ("post", "/orders")]
READS = {"Order": ["id", "status", "items", "total_cents"], "LineItem": ["sku", "quantity"]}


def order_url(base, order_id):
    return f"{base}/orders/{order_id}"


def summarize(order):
    count = sum(item["quantity"] for item in order["items"])
    return f"{order['id']} [{order['status']}] {count} item(s), {order['total_cents'] / 100:.2f}"
