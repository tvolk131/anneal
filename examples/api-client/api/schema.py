import json
from dataclasses import dataclass, fields
from pathlib import Path


@dataclass
class Item:
    title: str
    has_description: bool


if __name__ == "__main__":
    kinds = {str: "string", bool: "boolean", int: "number"}
    schema = {field.name: kinds[field.type] for field in fields(Item)}
    Path("item.json").write_text(json.dumps(schema, sort_keys=True) + "\n")
