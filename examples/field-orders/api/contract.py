"""Order contract. The JSON written here is the only thing codegen reads."""
import enum
import json
import typing
from dataclasses import dataclass, fields
from pathlib import Path


class Status(enum.Enum):
    PENDING = "pending"
    PAID = "paid"
    SHIPPED = "shipped"


@dataclass
class LineItem:
    sku: str
    quantity: int
    unit_cents: int


@dataclass
class Order:
    id: str
    status: Status
    items: list[LineItem]


def describe(kind):
    optional = typing.get_origin(kind) is typing.Union and type(None) in typing.get_args(kind)
    if optional:
        kind = next(arg for arg in typing.get_args(kind) if arg is not type(None))
    if typing.get_origin(kind) is list:
        name = "list:" + typing.get_args(kind)[0].__name__
    elif isinstance(kind, type) and issubclass(kind, enum.Enum):
        name = "enum:" + kind.__name__
    else:
        name = {str: "string", int: "integer", bool: "boolean"}[kind]
    return {"type": name, "required": not optional}


def contract():
    messages = {cls.__name__: {f.name: describe(f.type) for f in fields(cls)}
                for cls in (LineItem, Order)}
    return {"enums": {"Status": [s.value for s in Status]}, "messages": messages}


if __name__ == "__main__":
    Path("orders.json").write_text(json.dumps(contract(), indent=2, sort_keys=True) + "\n")
