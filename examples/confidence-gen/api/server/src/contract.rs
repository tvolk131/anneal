//! The public contract as data. Edit this module to change the API.

pub struct Order {
    pub id: i64,
    pub sku: String,
    pub quantity: i64,
}

pub enum Type {
    Integer,
    String,
    Ref(&'static str),
}

pub struct Field {
    pub name: &'static str,
    pub ty: Type,
    pub required: bool,
}

pub struct Schema {
    pub name: &'static str,
    pub fields: Vec<Field>,
}

pub struct Operation {
    pub id: &'static str,
    pub method: &'static str,
    pub path: &'static str,
    pub request: Option<&'static str>,
    pub status: u16,
    pub response: &'static str,
    pub list: bool,
}

pub struct Contract {
    pub title: &'static str,
    pub version: &'static str,
    pub schemas: Vec<Schema>,
    pub operations: Vec<Operation>,
}

fn field(name: &'static str, ty: Type, required: bool) -> Field {
    Field { name, ty, required }
}

pub fn contract() -> Contract {
    Contract {
        title: "Orders API",
        version: "1.0.0",
        schemas: vec![
            Schema {
                name: "NewOrder",
                fields: vec![
                    field("sku", Type::String, true),
                    field("quantity", Type::Integer, false),
                ],
            },
            Schema {
                name: "Order",
                fields: vec![
                    field("id", Type::Integer, true),
                    field("sku", Type::String, true),
                    field("quantity", Type::Integer, true),
                ],
            },
        ],
        operations: vec![
            Operation {
                id: "listOrders",
                method: "get",
                path: "/orders",
                request: None,
                status: 200,
                response: "Order",
                list: true,
            },
            Operation {
                id: "createOrder",
                method: "post",
                path: "/orders",
                request: Some("NewOrder"),
                status: 201,
                response: "Order",
                list: false,
            },
            Operation {
                id: "getOrder",
                method: "get",
                path: "/orders/{id}",
                request: None,
                status: 200,
                response: "Order",
                list: false,
            },
        ],
    }
}

fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A minimal pretty JSON value with insertion-ordered objects.
enum Json {
    Str(String),
    Bool(bool),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

fn obj(entries: Vec<(&str, Json)>) -> Json {
    Json::Obj(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
    )
}

fn s(text: &str) -> Json {
    Json::Str(text.to_owned())
}

fn reference(name: &str) -> Json {
    obj(vec![("$ref", s(&format!("#/components/schemas/{name}")))])
}

impl Json {
    fn write(&self, indent: usize, out: &mut String) {
        let pad = "  ".repeat(indent + 1);
        let close = "  ".repeat(indent);
        match self {
            Json::Str(text) => out.push_str(&quote(text)),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Arr(items) if items.is_empty() => out.push_str("[]"),
            Json::Obj(items) if items.is_empty() => out.push_str("{}"),
            Json::Arr(items) => {
                out.push_str("[\n");
                for (i, item) in items.iter().enumerate() {
                    out.push_str(&pad);
                    item.write(indent + 1, out);
                    out.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
                }
                out.push_str(&close);
                out.push(']');
            }
            Json::Obj(items) => {
                out.push_str("{\n");
                for (i, (key, value)) in items.iter().enumerate() {
                    out.push_str(&pad);
                    out.push_str(&quote(key));
                    out.push_str(": ");
                    value.write(indent + 1, out);
                    out.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
                }
                out.push_str(&close);
                out.push('}');
            }
        }
    }
}

fn type_json(ty: &Type) -> Json {
    match ty {
        Type::Integer => obj(vec![("type", s("integer"))]),
        Type::String => obj(vec![("type", s("string"))]),
        Type::Ref(name) => reference(name),
    }
}

fn schema_json(schema: &Schema) -> Json {
    let properties = schema
        .fields
        .iter()
        .map(|f| (f.name.to_owned(), type_json(&f.ty)))
        .collect();
    let required = schema
        .fields
        .iter()
        .filter(|f| f.required)
        .map(|f| s(f.name))
        .collect();
    obj(vec![
        ("type", s("object")),
        ("additionalProperties", Json::Bool(false)),
        ("properties", Json::Obj(properties)),
        ("required", Json::Arr(required)),
    ])
}

fn operation_json(op: &Operation) -> Json {
    let mut entries = vec![("operationId", s(op.id))];
    let params: Vec<Json> = op
        .path
        .split('/')
        .filter_map(|seg| seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')))
        .map(|name| {
            obj(vec![
                ("name", s(name)),
                ("in", s("path")),
                ("required", Json::Bool(true)),
                ("schema", obj(vec![("type", s("integer"))])),
            ])
        })
        .collect();
    if !params.is_empty() {
        entries.push(("parameters", Json::Arr(params)));
    }
    if let Some(request) = op.request {
        entries.push((
            "requestBody",
            obj(vec![
                ("required", Json::Bool(true)),
                (
                    "content",
                    obj(vec![(
                        "application/json",
                        obj(vec![("schema", reference(request))]),
                    )]),
                ),
            ]),
        ));
    }
    let body = if op.list {
        obj(vec![
            ("type", s("array")),
            ("items", reference(op.response)),
        ])
    } else {
        reference(op.response)
    };
    let status = op.status.to_string();
    entries.push((
        "responses",
        Json::Obj(vec![(
            status,
            obj(vec![
                ("description", s("OK")),
                (
                    "content",
                    obj(vec![("application/json", obj(vec![("schema", body)]))]),
                ),
            ]),
        )]),
    ));
    obj(entries)
}

pub fn render(contract: &Contract) -> String {
    let mut paths: Vec<(String, Json)> = Vec::new();
    for op in &contract.operations {
        let entry = (op.method.to_owned(), operation_json(op));
        match paths.iter_mut().find(|(path, _)| path == op.path) {
            Some((_, Json::Obj(methods))) => methods.push(entry),
            _ => paths.push((op.path.to_owned(), Json::Obj(vec![entry]))),
        }
    }
    let schemas = contract
        .schemas
        .iter()
        .map(|schema| (schema.name.to_owned(), schema_json(schema)))
        .collect();
    let doc = obj(vec![
        ("openapi", s("3.1.0")),
        (
            "info",
            obj(vec![
                ("title", s(contract.title)),
                ("version", s(contract.version)),
            ]),
        ),
        ("paths", Json::Obj(paths)),
        ("components", obj(vec![("schemas", Json::Obj(schemas))])),
    ]);
    let mut out = String::new();
    doc.write(0, &mut out);
    out.push('\n');
    out
}
