use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TypeMask(u8);

impl TypeMask {
    const NULL: u8 = 1 << 0;
    const BOOL: u8 = 1 << 1;
    const INT: u8 = 1 << 2;
    const NUM: u8 = 1 << 3;
    const STR: u8 = 1 << 4;
    const ARR: u8 = 1 << 5;
    const OBJ: u8 = 1 << 6;
    const ANY: u8 = 0x7f;

    #[inline]
    fn from_name(name: &str) -> u8 {
        match name {
            "null" => Self::NULL,
            "boolean" => Self::BOOL,
            "integer" => Self::INT,
            "number" => Self::NUM,
            "string" => Self::STR,
            "array" => Self::ARR,
            "object" => Self::OBJ,
            _ => Self::ANY,
        }
    }

    #[inline]
    pub(crate) const fn is_any(self) -> bool {
        self.0 == Self::ANY
    }

    #[inline]
    pub(crate) const fn allows_null(self) -> bool {
        (self.0 & Self::NULL) != 0
    }

    #[inline]
    pub(crate) const fn allows_bool(self) -> bool {
        (self.0 & Self::BOOL) != 0
    }

    #[inline]
    pub(crate) const fn allows_int(self) -> bool {
        (self.0 & Self::INT) != 0
    }

    #[inline]
    pub(crate) const fn allows_num(self) -> bool {
        (self.0 & Self::NUM) != 0
    }

    #[inline]
    pub(crate) const fn allows_str(self) -> bool {
        (self.0 & Self::STR) != 0
    }

    #[inline]
    pub(crate) const fn allows_arr(self) -> bool {
        (self.0 & Self::ARR) != 0
    }

    #[inline]
    pub(crate) const fn allows_obj(self) -> bool {
        (self.0 & Self::OBJ) != 0
    }

    #[inline]
    pub(crate) fn matches_value(self, value: &Value) -> bool {
        if self.0 == Self::ANY {
            return true;
        }
        match value {
            Value::Null => (self.0 & Self::NULL) != 0,
            Value::Bool(_) => (self.0 & Self::BOOL) != 0,
            Value::Number(n) => {
                if (self.0 & Self::NUM) != 0 {
                    true
                } else if (self.0 & Self::INT) != 0 {
                    is_json_integer(n)
                } else {
                    false
                }
            }
            Value::String(_) => (self.0 & Self::STR) != 0,
            Value::Array(_) => (self.0 & Self::ARR) != 0,
            Value::Object(_) => (self.0 & Self::OBJ) != 0,
        }
    }

    #[cold]
    fn describe(self) -> String {
        let mut parts = Vec::new();
        if (self.0 & Self::NULL) != 0 {
            parts.push("null");
        }
        if (self.0 & Self::BOOL) != 0 {
            parts.push("boolean");
        }
        if (self.0 & Self::NUM) != 0 {
            parts.push("number");
        } else if (self.0 & Self::INT) != 0 {
            parts.push("integer");
        }
        if (self.0 & Self::STR) != 0 {
            parts.push("string");
        }
        if (self.0 & Self::ARR) != 0 {
            parts.push("array");
        }
        if (self.0 & Self::OBJ) != 0 {
            parts.push("object");
        }
        parts.join(" | ")
    }
}

#[inline]
fn is_json_integer(n: &serde_json::Number) -> bool {
    if n.is_i64() || n.is_u64() {
        return true;
    }
    n.as_f64()
        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
}

#[cold]
fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if is_json_integer(n) => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

enum PathSeg {
    Key(Box<str>),
    Index(usize),
}

struct ValidationErr {
    /// Path segments collected in reverse order during unwind.
    path: Vec<PathSeg>,
    message: String,
}

impl ValidationErr {
    #[cold]
    fn new(message: String) -> Self {
        Self {
            path: Vec::new(),
            message,
        }
    }

    #[cold]
    fn with_key(mut self, key: &str) -> Self {
        self.path.push(PathSeg::Key(key.into()));
        self
    }

    #[cold]
    fn with_index(mut self, index: usize) -> Self {
        self.path.push(PathSeg::Index(index));
        self
    }

    #[cold]
    fn into_string(self) -> String {
        if self.path.is_empty() {
            return self.message;
        }
        let mut out = String::new();
        for seg in self.path.into_iter().rev() {
            match seg {
                PathSeg::Key(k) => {
                    if !out.is_empty() {
                        out.push('.');
                    }
                    out.push_str(&k);
                }
                PathSeg::Index(i) => {
                    out.push('[');
                    out.push_str(&i.to_string());
                    out.push(']');
                }
            }
        }
        out.push_str(": ");
        out.push_str(&self.message);
        out
    }
}

#[derive(Debug, Clone)]
pub(crate) enum AdditionalProps {
    Allow,
    Implicit,
    Deny,
    Schema(Box<CompiledSchema>),
}

#[derive(Debug, Clone)]
pub(crate) struct CompiledSchema {
    pub(crate) types: TypeMask,
    pub(crate) properties: Box<[(Box<str>, CompiledSchema)]>,
    pub(crate) required: Box<[Box<str>]>,
    pub(crate) additional: AdditionalProps,
    pub(crate) items: Option<Box<CompiledSchema>>,
    pub(crate) prefix_items: Box<[CompiledSchema]>,
    pub(crate) enum_values: Option<Box<[Value]>>,
    pub(crate) const_value: Option<Value>,
    pub(crate) any_of: Box<[CompiledSchema]>,
    pub(crate) one_of: Box<[CompiledSchema]>,
    pub(crate) all_of: Box<[CompiledSchema]>,
    pub(crate) not: Option<Box<CompiledSchema>>,
    pub(crate) minimum: Option<f64>,
    pub(crate) maximum: Option<f64>,
    pub(crate) exclusive_minimum: Option<f64>,
    pub(crate) exclusive_maximum: Option<f64>,
    pub(crate) min_length: Option<usize>,
    pub(crate) max_length: Option<usize>,
    pub(crate) min_items: Option<usize>,
    pub(crate) max_items: Option<usize>,
    pub(crate) declares_hand: bool,
}

impl CompiledSchema {
    pub(crate) fn compile(root: &Value) -> Option<Self> {
        let mut visited = Vec::new();
        let compiled = compile_node(root, root, &mut visited, 0)?;
        if compiled.is_unconstrained() {
            return None;
        }
        Some(compiled)
    }

    fn is_unconstrained(&self) -> bool {
        self.types.0 == TypeMask::ANY
            && self.properties.is_empty()
            && self.required.is_empty()
            && matches!(
                self.additional,
                AdditionalProps::Allow | AdditionalProps::Implicit
            )
            && self.items.is_none()
            && self.prefix_items.is_empty()
            && self.enum_values.is_none()
            && self.const_value.is_none()
            && self.any_of.is_empty()
            && self.one_of.is_empty()
            && self.all_of.is_empty()
            && self.not.is_none()
            && self.minimum.is_none()
            && self.maximum.is_none()
            && self.exclusive_minimum.is_none()
            && self.exclusive_maximum.is_none()
            && self.min_length.is_none()
            && self.max_length.is_none()
            && self.min_items.is_none()
            && self.max_items.is_none()
    }

    #[inline]
    pub(crate) fn lookup_property(&self, key: &str) -> Option<&CompiledSchema> {
        let props = &self.properties;
        if props.len() <= 8 {
            for (k, v) in props.iter() {
                if k.as_ref() == key {
                    return Some(v);
                }
            }
            None
        } else {
            props
                .binary_search_by(|(k, _)| k.as_ref().cmp(key))
                .ok()
                .map(|idx| &props[idx].1)
        }
    }

    #[inline]
    pub(crate) fn validate_root(&self, value: &Value) -> Result<(), String> {
        self.validate_at(value, true)
            .map_err(ValidationErr::into_string)
    }

    fn validate_at(&self, value: &Value, is_root: bool) -> Result<(), ValidationErr> {
        if !self.types.matches_value(value) {
            return Err(ValidationErr::new(format!(
                "expected {}, got {}",
                self.types.describe(),
                value_kind(value)
            )));
        }

        if let Some(expected) = &self.const_value
            && value != expected
        {
            return Err(ValidationErr::new(format!(
                "expected constant {expected}, got {value}"
            )));
        }

        if let Some(allowed) = &self.enum_values
            && !allowed.iter().any(|v| v == value)
        {
            return Err(ValidationErr::new(format!(
                "value {value} is not one of the allowed enum values"
            )));
        }

        match value {
            Value::Object(map) => {
                for req in self.required.iter() {
                    if !map.contains_key(req.as_ref()) {
                        return Err(ValidationErr::new(format!(
                            "missing required property '{req}'"
                        )));
                    }
                }
                for (k, v) in map {
                    if let Some(prop_schema) = self.lookup_property(k) {
                        if !prop_schema.is_unconstrained() {
                            prop_schema
                                .validate_at(v, false)
                                .map_err(|e| e.with_key(k))?;
                        }
                    } else if is_root && !self.declares_hand && k == "hand" {
                        if !v.is_string() {
                            return Err(ValidationErr::new(
                                "expected string for hand routing".to_owned(),
                            )
                            .with_key(k));
                        }
                    } else {
                        match &self.additional {
                            AdditionalProps::Allow | AdditionalProps::Implicit => {}
                            AdditionalProps::Deny => {
                                return Err(ValidationErr::new(format!("unknown property '{k}'")));
                            }
                            AdditionalProps::Schema(add_schema) => {
                                add_schema
                                    .validate_at(v, false)
                                    .map_err(|e| e.with_key(k))?;
                            }
                        }
                    }
                }
            }
            Value::Array(arr) => {
                if let Some(min) = self.min_items
                    && arr.len() < min
                {
                    return Err(ValidationErr::new(format!(
                        "expected at least {min} items, got {}",
                        arr.len()
                    )));
                }
                if let Some(max) = self.max_items
                    && arr.len() > max
                {
                    return Err(ValidationErr::new(format!(
                        "expected at most {max} items, got {}",
                        arr.len()
                    )));
                }
                if !self.prefix_items.is_empty() || self.items.is_some() {
                    for (i, item) in arr.iter().enumerate() {
                        if let Some(prefix) = self.prefix_items.get(i) {
                            prefix
                                .validate_at(item, false)
                                .map_err(|e| e.with_index(i))?;
                        } else if let Some(item_schema) = &self.items {
                            item_schema
                                .validate_at(item, false)
                                .map_err(|e| e.with_index(i))?;
                        }
                    }
                }
            }
            Value::String(s) => {
                if self.min_length.is_some() || self.max_length.is_some() {
                    let len = s.chars().count();
                    if let Some(min) = self.min_length
                        && len < min
                    {
                        return Err(ValidationErr::new(format!(
                            "string length {len} is less than minLength {min}"
                        )));
                    }
                    if let Some(max) = self.max_length
                        && len > max
                    {
                        return Err(ValidationErr::new(format!(
                            "string length {len} exceeds maxLength {max}"
                        )));
                    }
                }
            }
            Value::Number(n) => {
                if (self.minimum.is_some()
                    || self.maximum.is_some()
                    || self.exclusive_minimum.is_some()
                    || self.exclusive_maximum.is_some())
                    && let Some(f) = n.as_f64()
                {
                    if let Some(min) = self.minimum
                        && f < min
                    {
                        return Err(ValidationErr::new(format!(
                            "{f} is less than minimum {min}"
                        )));
                    }
                    if let Some(max) = self.maximum
                        && f > max
                    {
                        return Err(ValidationErr::new(format!("{f} exceeds maximum {max}")));
                    }
                    if let Some(emin) = self.exclusive_minimum
                        && f <= emin
                    {
                        return Err(ValidationErr::new(format!(
                            "{f} must be greater than {emin}"
                        )));
                    }
                    if let Some(emax) = self.exclusive_maximum
                        && f >= emax
                    {
                        return Err(ValidationErr::new(format!("{f} must be less than {emax}")));
                    }
                }
            }
            Value::Null | Value::Bool(_) => {}
        }

        if !self.all_of.is_empty() {
            for sub in self.all_of.iter() {
                sub.validate_at(value, is_root)?;
            }
        }
        if !self.any_of.is_empty()
            && !self
                .any_of
                .iter()
                .any(|sub| sub.validate_at(value, is_root).is_ok())
        {
            return Err(ValidationErr::new(
                "value did not match any allowed schema variant (anyOf)".to_owned(),
            ));
        }
        if !self.one_of.is_empty() {
            let matches = self
                .one_of
                .iter()
                .filter(|sub| sub.validate_at(value, is_root).is_ok())
                .count();
            if matches != 1 {
                return Err(ValidationErr::new(format!(
                    "value matched {matches} schema variants, expected exactly 1 (oneOf)"
                )));
            }
        }
        if let Some(not_schema) = &self.not
            && not_schema.validate_at(value, is_root).is_ok()
        {
            return Err(ValidationErr::new(
                "value matched disallowed schema (not)".to_owned(),
            ));
        }

        Ok(())
    }
}

fn resolve_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root);
    }
    root.pointer(pointer)
}

fn compile_node(
    root: &Value,
    node: &Value,
    visited: &mut Vec<String>,
    depth: usize,
) -> Option<CompiledSchema> {
    if depth > 32 {
        return None;
    }
    let Value::Object(map) = node else {
        return None;
    };

    if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
        if visited.iter().any(|r| r == reference) {
            return None;
        }
        if let Some(target) = resolve_ref(root, reference) {
            visited.push(reference.to_owned());
            let mut resolved = compile_node(root, target, visited, depth + 1);
            visited.pop();
            if map.len() == 1 {
                return resolved;
            }
            if let Some(ref_schema) = resolved.take() {
                let mut rest = map.clone();
                rest.remove("$ref");
                let mut sibling = compile_object(root, &rest, visited, depth + 1);
                let mut all = Vec::with_capacity(sibling.all_of.len() + 1);
                all.push(ref_schema);
                all.extend(sibling.all_of.into_vec());
                sibling.all_of = all.into_boxed_slice();
                return Some(sibling);
            }
        }
    }

    Some(compile_object(root, map, visited, depth))
}

fn compile_object(
    root: &Value,
    map: &Map<String, Value>,
    visited: &mut Vec<String>,
    depth: usize,
) -> CompiledSchema {
    let types = match map.get("type") {
        Some(Value::String(s)) => TypeMask(TypeMask::from_name(s)),
        Some(Value::Array(arr)) => {
            let mut mask = 0u8;
            for item in arr {
                if let Some(s) = item.as_str() {
                    mask |= TypeMask::from_name(s);
                }
            }
            TypeMask(if mask == 0 { TypeMask::ANY } else { mask })
        }
        _ => TypeMask(TypeMask::ANY),
    };

    let mut properties = Vec::new();
    let mut declares_hand = false;
    if let Some(Value::Object(props)) = map.get("properties") {
        properties.reserve(props.len());
        for (k, v) in props {
            if k == "hand" {
                declares_hand = true;
            }
            let compiled = compile_node(root, v, visited, depth + 1).unwrap_or_else(unconstrained);
            properties.push((k.clone().into_boxed_str(), compiled));
        }
        properties.sort_by(|a, b| a.0.cmp(&b.0));
    }

    let mut required = Vec::new();
    if let Some(Value::Array(req)) = map.get("required") {
        for item in req {
            if let Some(s) = item.as_str() {
                required.push(s.to_owned().into_boxed_str());
            }
        }
        required.sort();
    }

    let additional = match map.get("additionalProperties") {
        Some(Value::Bool(false)) => AdditionalProps::Deny,
        Some(Value::Bool(true)) => AdditionalProps::Allow,
        Some(Value::Object(_)) => match map
            .get("additionalProperties")
            .and_then(|v| compile_node(root, v, visited, depth + 1))
        {
            Some(s) if !s.is_unconstrained() => AdditionalProps::Schema(Box::new(s)),
            _ => AdditionalProps::Allow,
        },
        _ => AdditionalProps::Implicit,
    };

    let items = map
        .get("items")
        .and_then(|v| compile_node(root, v, visited, depth + 1))
        .filter(|s| !s.is_unconstrained())
        .map(Box::new);

    let prefix_items = map
        .get("prefixItems")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| compile_node(root, v, visited, depth + 1).unwrap_or_else(unconstrained))
                .collect::<Vec<_>>()
                .into_boxed_slice()
        })
        .unwrap_or_default();

    let enum_values = map
        .get("enum")
        .and_then(Value::as_array)
        .map(|arr| arr.clone().into_boxed_slice());

    let const_value = map.get("const").cloned();

    let compile_list = |key: &str, visited: &mut Vec<String>| -> Box<[CompiledSchema]> {
        map.get(key)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| compile_node(root, v, visited, depth + 1))
                    .collect::<Vec<_>>()
                    .into_boxed_slice()
            })
            .unwrap_or_default()
    };

    let any_of = compile_list("anyOf", visited);
    let one_of = compile_list("oneOf", visited);
    let all_of = compile_list("allOf", visited);
    let not = map
        .get("not")
        .and_then(|v| compile_node(root, v, visited, depth + 1))
        .map(Box::new);

    let minimum = map.get("minimum").and_then(Value::as_f64);
    let maximum = map.get("maximum").and_then(Value::as_f64);
    let exclusive_minimum = map.get("exclusiveMinimum").and_then(Value::as_f64);
    let exclusive_maximum = map.get("exclusiveMaximum").and_then(Value::as_f64);
    let min_length = map
        .get("minLength")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let max_length = map
        .get("maxLength")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let min_items = map
        .get("minItems")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let max_items = map
        .get("maxItems")
        .and_then(Value::as_u64)
        .map(|v| v as usize);

    CompiledSchema {
        types,
        properties: properties.into_boxed_slice(),
        required: required.into_boxed_slice(),
        additional,
        items,
        prefix_items,
        enum_values,
        const_value,
        any_of,
        one_of,
        all_of,
        not,
        minimum,
        maximum,
        exclusive_minimum,
        exclusive_maximum,
        min_length,
        max_length,
        min_items,
        max_items,
        declares_hand,
    }
}

fn unconstrained() -> CompiledSchema {
    CompiledSchema {
        types: TypeMask(TypeMask::ANY),
        properties: Box::new([]),
        required: Box::new([]),
        additional: AdditionalProps::Allow,
        items: None,
        prefix_items: Box::new([]),
        enum_values: None,
        const_value: None,
        any_of: Box::new([]),
        one_of: Box::new([]),
        all_of: Box::new([]),
        not: None,
        minimum: None,
        maximum: None,
        exclusive_minimum: None,
        exclusive_maximum: None,
        min_length: None,
        max_length: None,
        min_items: None,
        max_items: None,
        declares_hand: false,
    }
}

#[cfg(test)]
mod tests {
    use super::CompiledSchema;
    use serde_json::json;

    #[test]
    fn validates_object_required_and_additional_properties() {
        let schema = CompiledSchema::compile(&json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "minLength": 1 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100 },
                "tags": { "type": "array", "items": { "type": "string" }, "maxItems": 3 }
            },
            "required": ["path"],
            "additionalProperties": false
        }))
        .expect("schema compiles");

        assert!(schema.validate_root(&json!({ "path": "a.rs" })).is_ok());
        assert!(
            schema
                .validate_root(&json!({ "path": "a.rs", "limit": 10, "tags": ["x", "y"] }))
                .is_ok()
        );

        let err = schema.validate_root(&json!({})).unwrap_err();
        assert!(err.contains("missing required property 'path'"), "{err}");

        let err = schema
            .validate_root(&json!({ "path": "a.rs", "extra": 1 }))
            .unwrap_err();
        assert!(err.contains("unknown property 'extra'"), "{err}");

        let err = schema
            .validate_root(&json!({ "path": "a.rs", "limit": 1.5 }))
            .unwrap_err();
        assert!(err.contains("limit: expected integer, got number"), "{err}");

        let err = schema
            .validate_root(&json!({ "path": "a.rs", "tags": ["ok", 42] }))
            .unwrap_err();
        assert!(
            err.contains("tags[1]: expected string, got integer"),
            "{err}"
        );
    }

    #[test]
    fn root_hand_routing_property_is_allowed_only_at_root() {
        let schema = CompiledSchema::compile(&json!({
            "type": "object",
            "properties": {
                "cmd": { "type": "string" },
                "nested": {
                    "type": "object",
                    "properties": { "a": { "type": "string" } },
                    "additionalProperties": false
                }
            },
            "required": ["cmd"],
            "additionalProperties": false
        }))
        .expect("schema compiles");

        assert!(
            schema
                .validate_root(&json!({ "cmd": "ls", "hand": "mac-1" }))
                .is_ok()
        );
        let err = schema
            .validate_root(&json!({ "cmd": "ls", "hand": 123 }))
            .unwrap_err();
        assert!(err.contains("hand: expected string"), "{err}");

        let err = schema
            .validate_root(&json!({ "cmd": "ls", "nested": { "hand": "mac-1" } }))
            .unwrap_err();
        assert!(err.contains("nested: unknown property 'hand'"), "{err}");
    }

    #[test]
    fn supports_refs_unions_enums_and_combinators() {
        let schema = CompiledSchema::compile(&json!({
            "$defs": {
                "mode": { "enum": ["fast", "full"] }
            },
            "type": "object",
            "properties": {
                "mode": { "$ref": "#/$defs/mode" },
                "nullable": { "type": ["string", "null"] },
                "choice": {
                    "oneOf": [
                        { "type": "integer", "minimum": 0 },
                        { "type": "string" }
                    ]
                }
            },
            "required": ["mode"]
        }))
        .expect("schema compiles");

        assert!(
            schema
                .validate_root(&json!({ "mode": "fast", "nullable": null, "choice": 5 }))
                .is_ok()
        );
        assert!(schema.validate_root(&json!({ "mode": "invalid" })).is_err());
        assert!(
            schema
                .validate_root(&json!({ "mode": "full", "choice": -1 }))
                .is_err()
        );
    }

    #[test]
    fn self_referential_ref_does_not_infinite_loop() {
        let schema = CompiledSchema::compile(&json!({
            "$defs": {
                "node": {
                    "type": "object",
                    "properties": {
                        "next": { "$ref": "#/$defs/node" }
                    }
                }
            },
            "$ref": "#/$defs/node"
        }))
        .expect("schema compiles");
        assert!(schema.validate_root(&json!({ "next": {} })).is_ok());
        assert!(schema.validate_root(&json!("bad")).is_err());
    }
}
