"""Inventory service: a WSGI app and the OpenAPI document generated from it.

`python3 service.py` prints the OpenAPI document. The route table and the
schemas below are the single source for both, as in a framework-generated
spec. Standard library only.
"""
import json
import sys
from urllib.parse import parse_qs

SCHEMAS = {
    "Item": {
        "type": "object",
        "required": ["id", "title", "quantity"],
        "properties": {
            "id": {"type": "integer"},
            "title": {"type": "string", "maxLength": 255},
            "description": {"anyOf": [{"type": "string"}, {"type": "null"}]},
            "quantity": {"type": "integer", "minimum": 0},
            "tags": {"type": "array", "items": {"type": "string"}},
        },
    },
    "ItemCreate": {
        "type": "object",
        "required": ["title"],
        "properties": {
            "title": {"type": "string", "minLength": 1, "maxLength": 255},
            "description": {"anyOf": [{"type": "string"}, {"type": "null"}]},
            "quantity": {"type": "integer", "minimum": 0, "default": 0},
            "tags": {"type": "array", "items": {"type": "string"}},
        },
    },
    "ItemList": {
        "type": "object",
        "required": ["data", "count"],
        "properties": {
            "data": {"type": "array", "items": {"$ref": "#/components/schemas/Item"}},
            "count": {"type": "integer"},
        },
    },
    "Error": {
        "type": "object",
        "required": ["detail"],
        "properties": {"detail": {"type": "string"}},
    },
}


def json_body(ref, description):
    return {"description": description,
            "content": {"application/json": {"schema": {"$ref": "#/components/schemas/" + ref}}}}


PATHS = {
    "/items": {
        "get": {
            "operationId": "list_items",
            "parameters": [
                {"name": "limit", "in": "query", "required": False,
                 "schema": {"type": "integer", "minimum": 1, "maximum": 100, "default": 20}},
            ],
            "responses": {"200": json_body("ItemList", "Items")},
        },
        "post": {
            "operationId": "create_item",
            "requestBody": {"required": True, "content": {"application/json": {
                "schema": {"$ref": "#/components/schemas/ItemCreate"}}}},
            "responses": {"201": json_body("Item", "Created"), "422": json_body("Error", "Invalid")},
        },
    },
    "/items/{item_id}": {
        "get": {
            "operationId": "read_item",
            "parameters": [{"name": "item_id", "in": "path", "required": True, "schema": {"type": "integer"}}],
            "responses": {"200": json_body("Item", "Item"), "404": json_body("Error", "Not found")},
        },
    },
    "/health": {
        "get": {"operationId": "health", "responses": {"204": {"description": "Healthy"}}},
    },
}


def openapi():
    return {
        "openapi": "3.1.0",
        "info": {"title": "Inventory", "version": "1.1.0"},
        "paths": PATHS,
        "components": {"schemas": SCHEMAS},
    }


ITEMS = {
    1: {"id": 1, "title": "Desk", "description": "Oak", "quantity": 3, "tags": ["office"]},
    2: {"id": 2, "title": "Lamp", "description": None, "quantity": 0, "tags": []},
}


def render(item):
    return dict(item)


def respond(start_response, status, body=None):
    if body is None:
        start_response(status, [])
        return [b""]
    data = json.dumps(body, sort_keys=True).encode()
    start_response(status, [("Content-Type", "application/json"), ("Content-Length", str(len(data)))])
    return [data]


def app(environ, start_response):
    method, path = environ["REQUEST_METHOD"], environ.get("PATH_INFO", "")
    if path == "/health" and method == "GET":
        return respond(start_response, "204 No Content")
    if path == "/items" and method == "GET":
        query = parse_qs(environ.get("QUERY_STRING", ""))
        limit = int(query.get("limit", ["20"])[0])
        rows = [render(ITEMS[k]) for k in sorted(ITEMS)][:limit]
        return respond(start_response, "200 OK", {"data": rows, "count": len(rows)})
    if path == "/items" and method == "POST":
        size = int(environ.get("CONTENT_LENGTH") or 0)
        try:
            payload = json.loads(environ["wsgi.input"].read(size) or b"null")
        except ValueError:
            payload = None
        if not isinstance(payload, dict) or not payload.get("title"):
            return respond(start_response, "422 Unprocessable Entity", {"detail": "title is required"})
        item = {"id": max(ITEMS) + 1, "title": payload["title"], "description": payload.get("description"),
                "quantity": payload.get("quantity", 0), "tags": payload.get("tags", [])}
        return respond(start_response, "201 Created", render(item))
    if path.startswith("/items/") and method == "GET":
        try:
            item = ITEMS.get(int(path.rsplit("/", 1)[1]))
        except ValueError:
            item = None
        if item is None:
            return respond(start_response, "404 Not Found", {"detail": "Item not found"})
        return respond(start_response, "200 OK", render(item))
    return respond(start_response, "404 Not Found", {"detail": "Not found"})


if __name__ == "__main__":
    json.dump(openapi(), sys.stdout, indent=2, sort_keys=True)
    sys.stdout.write("\n")
