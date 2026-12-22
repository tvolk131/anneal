"""Tiny declarative route table rendered as OpenAPI 3.1 (standard library only).

Real services usually get this from FastAPI (`openapi_spec_workspace`); the
example keeps the producer dependency-free so it runs offline and fast.
"""

import dataclasses
import typing

ROUTES = []
SCALARS = {str: {"type": "string"}, int: {"type": "integer"}, bool: {"type": "boolean"}, float: {"type": "number"}}


def route(method, path, *, response, body=None, query=(), summary=""):
    def register(handler):
        ROUTES.append({"method": method, "path": path, "response": response, "body": body,
                       "query": query, "summary": summary or handler.__name__, "handler": handler})
        return handler
    return register


def _schema(tp, components):
    origin = typing.get_origin(tp)
    if origin is list:
        return {"type": "array", "items": _schema(typing.get_args(tp)[0], components)}
    if origin is typing.Literal:
        return {"type": "string", "enum": list(typing.get_args(tp))}
    if origin in (typing.Union, getattr(__import__("types"), "UnionType", None)):
        inner = [a for a in typing.get_args(tp) if a is not type(None)]
        return {"anyOf": [_schema(inner[0], components), {"type": "null"}]}
    if dataclasses.is_dataclass(tp):
        name = tp.__name__
        if name not in components:
            components[name] = {}
            hints = typing.get_type_hints(tp)
            fields = dataclasses.fields(tp)
            components[name] = {
                "type": "object",
                "properties": {f.name: _schema(hints[f.name], components) for f in fields},
                "required": [f.name for f in fields
                             if f.default is dataclasses.MISSING and f.default_factory is dataclasses.MISSING],
            }
        return {"$ref": f"#/components/schemas/{name}"}
    return dict(SCALARS[tp])


def openapi(title, version):
    components, paths = {}, {}
    for r in ROUTES:
        op = {"operationId": r["handler"].__name__, "summary": r["summary"], "responses": {
            "200": {"description": "OK", "content": {"application/json": {"schema": _schema(r["response"], components)}}}}}
        params = [{"name": seg[1:-1], "in": "path", "required": True, "schema": {"type": "string"}}
                  for seg in r["path"].split("/") if seg.startswith("{")]
        params += [{"name": n, "in": "query", "required": req, "schema": _schema(t, components)} for n, t, req in r["query"]]
        if params:
            op["parameters"] = params
        if r["body"] is not None:
            op["requestBody"] = {"required": True, "content": {"application/json": {"schema": _schema(r["body"], components)}}}
        paths.setdefault(r["path"], {})[r["method"]] = op
    return {"openapi": "3.1.0", "info": {"title": title, "version": version}, "paths": paths,
            "components": {"schemas": components}}
