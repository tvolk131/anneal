"""Orders service: models, routes and handler implementations."""

import dataclasses
import typing

from orders_api.schema import openapi, route

API_VERSION = "1.4.0"
ORDERS = {}


@dataclasses.dataclass
class LineItem:
    sku: str
    quantity: int
    unit_price_cents: int


@dataclasses.dataclass
class Order:
    id: str
    customer_id: str
    status: typing.Literal["open", "paid", "shipped"]
    items: list[LineItem]
    total_cents: int
    note: str | None = None


@dataclasses.dataclass
class NewOrder:
    customer_id: str
    items: list[LineItem]
    note: str | None = None


def order_total(items):
    return sum(i.quantity * i.unit_price_cents for i in items)


@route("get", "/orders/{order_id}", response=Order)
def get_order(order_id):
    return ORDERS[order_id]


@route("get", "/orders", response=list[Order], query=[("customer_id", str, False)])
def list_orders(customer_id=None):
    return [o for o in ORDERS.values() if customer_id in (None, o.customer_id)]


@route("post", "/orders", response=Order, body=NewOrder)
def create_order(new):
    order = Order(id=f"ord_{len(ORDERS) + 1}", customer_id=new.customer_id, status="open",
                  items=new.items, total_cents=order_total(new.items), note=new.note)
    ORDERS[order.id] = order
    return order


def spec():
    return openapi("Orders", API_VERSION)
