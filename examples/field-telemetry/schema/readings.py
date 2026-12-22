"""Sensor reading contract shared by the Python collector and the Rust monitor."""
import json
import typing
from dataclasses import dataclass, fields
from pathlib import Path


@dataclass
class Reading:
    sensor: str
    celsius_milli: int
    ok: bool


def describe(kind):
    optional = typing.get_origin(kind) is typing.Union and type(None) in typing.get_args(kind)
    if optional:
        kind = next(arg for arg in typing.get_args(kind) if arg is not type(None))
    return {"type": {str: "string", int: "integer", bool: "boolean"}[kind], "required": not optional}


if __name__ == "__main__":
    contract = {"Reading": [dict(name=f.name, **describe(f.type)) for f in fields(Reading)]}
    Path("readings.json").write_text(json.dumps(contract, indent=2, sort_keys=True) + "\n")
