use serde_json::Value;

use crate::cell::CellTools;
use crate::schema::{AdditionalProps, CompiledSchema, TypeMask};

const MAX_DEPTH: u32 = 64;

#[derive(Clone, Debug, PartialEq)]
enum AdditionalTy {
    AllowAny,
    Deny,
    Typed(Box<Ty>),
}

#[derive(Clone, Debug, PartialEq)]
struct PropTy {
    name: Box<str>,
    ty: Ty,
    optional: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct ObjTy {
    props: Vec<PropTy>,
    additional: AdditionalTy,
    closed: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct FuncTy {
    params: Vec<(Box<str>, Ty, bool)>,
    ret: Box<Ty>,
}

#[derive(Clone, Debug, PartialEq)]
enum Ty {
    Any,
    Null,
    Undefined,
    Bool,
    Int,
    Number,
    String,
    StrLit(Box<str>),
    Array(Box<Self>),
    Tuple(Box<[Self]>),
    Promise(Box<Self>),
    Object(ObjTy),
    Union(Box<[Self]>),
    Func(FuncTy),
}

impl Ty {
    fn from_schema(schema: &CompiledSchema, is_output: bool, depth: u32) -> Self {
        if depth >= MAX_DEPTH {
            return Self::Any;
        }
        if !schema.any_of.is_empty() {
            let arms: Vec<Self> = schema
                .any_of
                .iter()
                .map(|s| Self::from_schema(s, is_output, depth + 1))
                .collect();
            return Self::union(arms);
        }
        if !schema.one_of.is_empty() {
            let arms: Vec<Self> = schema
                .one_of
                .iter()
                .map(|s| Self::from_schema(s, is_output, depth + 1))
                .collect();
            return Self::union(arms);
        }
        if let Some(val) = &schema.const_value {
            return Self::from_json_value(val);
        }
        if let Some(allowed) = &schema.enum_values {
            let arms: Vec<Self> = allowed.iter().map(Self::from_json_value).collect();
            return Self::union(arms);
        }

        let mask = schema.types;
        if mask.is_any()
            && schema.properties.is_empty()
            && schema.items.is_none()
            && schema.prefix_items.is_empty()
            && matches!(
                schema.additional,
                AdditionalProps::Allow | AdditionalProps::Implicit
            )
        {
            return Self::Any;
        }

        let mut arms = Vec::new();
        if mask.allows_null() && !mask.is_any() {
            arms.push(Self::Null);
        }
        if mask.allows_bool() && !mask.is_any() {
            arms.push(Self::Bool);
        }
        if mask.allows_num() && !mask.is_any() {
            arms.push(Self::Number);
        } else if mask.allows_int() && !mask.is_any() {
            arms.push(Self::Int);
        }
        if mask.allows_str() && !mask.is_any() {
            arms.push(Self::String);
        }
        if (mask.allows_arr() && !mask.is_any())
            || schema.items.is_some()
            || !schema.prefix_items.is_empty()
        {
            if !schema.prefix_items.is_empty() {
                let elems: Vec<Self> = schema
                    .prefix_items
                    .iter()
                    .map(|s| Self::from_schema(s, is_output, depth + 1))
                    .collect();
                arms.push(Self::Tuple(elems.into_boxed_slice()));
            } else if let Some(item) = &schema.items {
                arms.push(Self::Array(Box::new(Self::from_schema(
                    item,
                    is_output,
                    depth + 1,
                ))));
            } else {
                arms.push(Self::Array(Box::new(Self::Any)));
            }
        }
        if (mask.allows_obj() && !mask.is_any())
            || !schema.properties.is_empty()
            || !matches!(
                schema.additional,
                AdditionalProps::Allow | AdditionalProps::Implicit
            )
        {
            let mut props = Vec::with_capacity(schema.properties.len());
            for (k, v) in schema.properties.iter() {
                let is_req = schema.required.iter().any(|r| r.as_ref() == k.as_ref());
                props.push(PropTy {
                    name: k.clone(),
                    ty: Self::from_schema(v, is_output, depth + 1),
                    optional: !is_req,
                });
            }
            let (additional, closed) = match &schema.additional {
                AdditionalProps::Deny => (AdditionalTy::Deny, true),
                AdditionalProps::Allow => (AdditionalTy::AllowAny, false),
                AdditionalProps::Implicit => {
                    if is_output && !props.is_empty() {
                        (AdditionalTy::Deny, true)
                    } else {
                        (AdditionalTy::AllowAny, false)
                    }
                }
                AdditionalProps::Schema(sub) => (
                    AdditionalTy::Typed(Box::new(Self::from_schema(sub, is_output, depth + 1))),
                    false,
                ),
            };
            arms.push(Self::Object(ObjTy {
                props,
                additional,
                closed,
            }));
        }

        if arms.is_empty() {
            Self::Any
        } else {
            Self::union(arms)
        }
    }

    fn from_json_value(v: &Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Bool,
            Value::Number(n) => {
                if n.is_i64() || n.is_u64() {
                    Self::Int
                } else {
                    Self::Number
                }
            }
            Value::String(s) => Self::StrLit(s.clone().into_boxed_str()),
            Value::Array(_) => Self::Array(Box::new(Self::Any)),
            Value::Object(_) => Self::Object(ObjTy {
                props: Vec::new(),
                additional: AdditionalTy::AllowAny,
                closed: false,
            }),
        }
    }

    fn union(items: Vec<Self>) -> Self {
        let mut flat = Vec::new();
        for item in items {
            match item {
                Self::Union(inner) => {
                    for sub in inner.into_vec() {
                        if !flat.contains(&sub) {
                            flat.push(sub);
                        }
                    }
                }
                other => {
                    if !flat.contains(&other) {
                        flat.push(other);
                    }
                }
            }
        }
        match flat.len() {
            0 => Self::Any,
            1 => flat.into_iter().next().unwrap_or(Self::Any),
            _ => Self::Union(flat.into_boxed_slice()),
        }
    }

    fn unwrap_promise(&self) -> Self {
        match self {
            Self::Promise(inner) => inner.as_ref().clone(),
            Self::Union(arms) => {
                let mapped: Vec<Self> = arms.iter().map(Self::unwrap_promise).collect();
                Self::union(mapped)
            }
            other => other.clone(),
        }
    }

    fn strip_nullish(&self) -> Self {
        match self {
            Self::Union(arms) => {
                let kept: Vec<Self> = arms
                    .iter()
                    .filter(|t| !matches!(t, Self::Null | Self::Undefined))
                    .cloned()
                    .collect();
                if kept.is_empty() {
                    Self::Undefined
                } else {
                    Self::union(kept)
                }
            }
            other => other.clone(),
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Any => "any".to_owned(),
            Self::Null => "null".to_owned(),
            Self::Undefined => "undefined".to_owned(),
            Self::Bool => "boolean".to_owned(),
            Self::Int => "integer".to_owned(),
            Self::Number => "number".to_owned(),
            Self::String => "string".to_owned(),
            Self::StrLit(s) => format!("\"{s}\""),
            Self::Array(elem) => format!("{}[]", elem.describe()),
            Self::Tuple(elems) => {
                let parts: Vec<String> = elems.iter().map(Self::describe).collect();
                format!("[{}]", parts.join(", "))
            }
            Self::Promise(inner) => format!("Promise<{}>", inner.describe()),
            Self::Object(obj) => {
                if obj.props.is_empty() {
                    return "object".to_owned();
                }
                let limit = obj.props.len().min(8);
                let mut parts: Vec<String> = obj.props[..limit]
                    .iter()
                    .map(|p| {
                        if p.optional {
                            format!("{}?", p.name)
                        } else {
                            p.name.to_string()
                        }
                    })
                    .collect();
                if obj.props.len() > limit {
                    parts.push(format!("... +{} more", obj.props.len() - limit));
                }
                format!("{{ {} }}", parts.join(", "))
            }
            Self::Union(arms) => {
                let parts: Vec<String> = arms.iter().map(Self::describe).collect();
                parts.join(" | ")
            }
            Self::Func(_) => "function".to_owned(),
        }
    }

    fn is_assignable_to(&self, target: &Self, depth: u32) -> bool {
        if depth >= MAX_DEPTH {
            return true;
        }
        if matches!(self, Self::Any) || matches!(target, Self::Any) {
            return true;
        }
        if let Self::Union(src_arms) = self {
            return src_arms
                .iter()
                .all(|arm| arm.is_assignable_to(target, depth + 1));
        }
        if let Self::Union(dst_arms) = target {
            return dst_arms
                .iter()
                .any(|arm| self.is_assignable_to(arm, depth + 1));
        }
        match (self, target) {
            (Self::Null, Self::Null)
            | (Self::Undefined, Self::Undefined)
            | (Self::Bool, Self::Bool)
            | (Self::Int, Self::Int | Self::Number)
            | (Self::Number, Self::Number | Self::Int)
            | (Self::String, Self::String)
            | (Self::StrLit(_), Self::String)
            | (Self::Func(_), Self::Func(_)) => true,
            (Self::StrLit(a), Self::StrLit(b)) => a == b,
            (Self::Array(a), Self::Array(b)) => a.is_assignable_to(b, depth + 1),
            (Self::Tuple(elems), Self::Array(b)) => {
                elems.iter().all(|e| e.is_assignable_to(b, depth + 1))
            }
            (Self::Tuple(a), Self::Tuple(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|(x, y)| x.is_assignable_to(y, depth + 1))
            }
            (Self::Promise(a), Self::Promise(b)) => a.is_assignable_to(b, depth + 1),
            (Self::Object(src), Self::Object(dst)) => {
                for req in &dst.props {
                    if let Some(found) = src.props.iter().find(|p| p.name == req.name) {
                        if !found.ty.is_assignable_to(&req.ty, depth + 1) {
                            return false;
                        }
                    } else if !req.optional && src.closed {
                        return false;
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn check_against_schema(
        &self,
        schema: &CompiledSchema,
        is_root: bool,
        depth: u32,
    ) -> Result<(), String> {
        if depth >= MAX_DEPTH || matches!(self, Self::Any) {
            return Ok(());
        }
        if let Self::Union(arms) = self {
            for arm in arms.iter() {
                arm.check_against_schema(schema, is_root, depth + 1)?;
            }
            return Ok(());
        }
        if !schema.any_of.is_empty() {
            if schema
                .any_of
                .iter()
                .any(|sub| self.check_against_schema(sub, is_root, depth + 1).is_ok())
            {
                return Ok(());
            }
            return Err(format!(
                "type '{}' does not match any allowed variant",
                self.describe()
            ));
        }
        if !schema.one_of.is_empty() {
            if schema
                .one_of
                .iter()
                .any(|sub| self.check_against_schema(sub, is_root, depth + 1).is_ok())
            {
                return Ok(());
            }
            return Err(format!(
                "type '{}' does not match any allowed variant",
                self.describe()
            ));
        }

        let mask = schema.types;
        if !mask.is_any() {
            let ok = match self {
                Self::Any => true,
                Self::Null => mask.allows_null(),
                Self::Undefined => false,
                Self::Bool => mask.allows_bool(),
                Self::Int => mask.allows_int() || mask.allows_num(),
                Self::Number => mask.allows_num() || mask.allows_int(),
                Self::String | Self::StrLit(_) => mask.allows_str(),
                Self::Array(_) | Self::Tuple(_) => mask.allows_arr(),
                Self::Object(_) => mask.allows_obj(),
                Self::Promise(_) | Self::Func(_) | Self::Union(_) => false,
            };
            if !ok {
                return Err(format!(
                    "expected {}, got {}",
                    describe_mask(mask),
                    self.describe()
                ));
            }
        }

        if let Self::StrLit(s) = self {
            if let Some(Value::String(expected)) = &schema.const_value
                && s.as_ref() != expected.as_str()
            {
                return Err(format!("expected \"{expected}\", got \"{s}\""));
            }
            if let Some(allowed) = &schema.enum_values
                && !allowed.iter().any(|v| v.as_str() == Some(s.as_ref()))
            {
                return Err(format!("\"{s}\" is not an allowed enum value"));
            }
        }

        if let Self::Object(obj) = self {
            if obj.closed {
                for req in schema.required.iter() {
                    if !obj.props.iter().any(|p| p.name.as_ref() == req.as_ref()) {
                        return Err(format!("missing required property '{req}'"));
                    }
                }
            }
            for prop in &obj.props {
                if let Some(prop_schema) = schema.lookup_property(&prop.name) {
                    prop.ty
                        .check_against_schema(prop_schema, false, depth + 1)
                        .map_err(|e| format!("{}: {e}", prop.name))?;
                } else if is_root && !schema.declares_hand && prop.name.as_ref() == "hand" {
                    if !matches!(prop.ty, Self::Any | Self::String | Self::StrLit(_)) {
                        return Err("hand: expected string for hand routing".to_owned());
                    }
                } else {
                    match &schema.additional {
                        AdditionalProps::Allow | AdditionalProps::Implicit => {}
                        AdditionalProps::Deny => {
                            return Err(format!("unknown property '{}'", prop.name));
                        }
                        AdditionalProps::Schema(sub) => {
                            prop.ty
                                .check_against_schema(sub, false, depth + 1)
                                .map_err(|e| format!("{}: {e}", prop.name))?;
                        }
                    }
                }
            }
        }

        if let (Self::Array(elem), Some(item_schema)) = (self, &schema.items) {
            elem.check_against_schema(item_schema, false, depth + 1)
                .map_err(|e| format!("[]: {e}"))?;
        }
        if let (Self::Tuple(elems), Some(item_schema)) = (self, &schema.items) {
            for (idx, elem) in elems.iter().enumerate() {
                elem.check_against_schema(item_schema, false, depth + 1)
                    .map_err(|e| format!("[{idx}]: {e}"))?;
            }
        }

        Ok(())
    }

    fn property(&self, prop: &str, optional_chain: bool, line: u32) -> Result<Self, String> {
        match self {
            Self::Any => Ok(Self::Any),
            Self::Promise(_) => {
                if matches!(prop, "then" | "catch" | "finally") {
                    Ok(Self::any_func())
                } else {
                    Err(format!(
                        "TypeError at line {line}: property '{prop}' does not exist on {} (did you forget 'await'?)",
                        self.describe()
                    ))
                }
            }
            Self::Null | Self::Undefined => {
                if optional_chain {
                    Ok(Self::Undefined)
                } else {
                    Err(format!(
                        "TypeError at line {line}: cannot read property '{prop}' of {}",
                        self.describe()
                    ))
                }
            }
            Self::Object(obj) => {
                if let Some(found) = obj.props.iter().find(|p| p.name.as_ref() == prop) {
                    return Ok(found.ty.clone());
                }
                if is_object_proto(prop) {
                    return Ok(Self::any_func());
                }
                match &obj.additional {
                    AdditionalTy::AllowAny => Ok(Self::Any),
                    AdditionalTy::Typed(t) => Ok(t.as_ref().clone()),
                    AdditionalTy::Deny => Err(format!(
                        "TypeError at line {line}: property '{prop}' does not exist on type {}",
                        self.describe()
                    )),
                }
            }
            Self::String | Self::StrLit(_) => string_property(prop, line),
            Self::Array(elem) => array_property(elem, prop, line),
            Self::Tuple(elems) => {
                let elem = Self::union(elems.to_vec());
                array_property(&elem, prop, line)
            }
            Self::Int | Self::Number => number_property(prop, line),
            Self::Bool => bool_property(prop, line),
            Self::Func(_) => {
                if matches!(
                    prop,
                    "call" | "apply" | "bind" | "toString" | "name" | "length"
                ) {
                    Ok(if matches!(prop, "name") {
                        Self::String
                    } else if prop == "length" {
                        Self::Number
                    } else {
                        Self::any_func()
                    })
                } else {
                    Ok(Self::Any)
                }
            }
            Self::Union(arms) => {
                if arms.iter().any(|a| matches!(a, Self::Any)) {
                    return Ok(Self::Any);
                }
                let mut found = Vec::new();
                let mut first_err: Option<String> = None;
                for arm in arms.iter() {
                    if matches!(arm, Self::Null | Self::Undefined) {
                        continue;
                    }
                    match arm.property(prop, optional_chain, line) {
                        Ok(ty) => found.push(ty),
                        Err(err) => {
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                    }
                }
                if !found.is_empty() {
                    Ok(Self::union(found))
                } else if optional_chain {
                    Ok(Self::Undefined)
                } else {
                    Err(first_err.unwrap_or_else(|| {
                        format!(
                            "TypeError at line {line}: property '{prop}' does not exist on type {}",
                            self.describe()
                        )
                    }))
                }
            }
        }
    }

    fn any_func() -> Self {
        Self::Func(FuncTy {
            params: Vec::new(),
            ret: Box::new(Self::Any),
        })
    }

    fn func_returning(ret: Self) -> Self {
        Self::Func(FuncTy {
            params: Vec::new(),
            ret: Box::new(ret),
        })
    }
}

fn describe_mask(mask: TypeMask) -> String {
    let mut parts = Vec::new();
    if mask.allows_null() {
        parts.push("null");
    }
    if mask.allows_bool() {
        parts.push("boolean");
    }
    if mask.allows_num() {
        parts.push("number");
    } else if mask.allows_int() {
        parts.push("integer");
    }
    if mask.allows_str() {
        parts.push("string");
    }
    if mask.allows_arr() {
        parts.push("array");
    }
    if mask.allows_obj() {
        parts.push("object");
    }
    if parts.is_empty() {
        "any".to_owned()
    } else {
        parts.join(" | ")
    }
}

fn is_object_proto(prop: &str) -> bool {
    matches!(
        prop,
        "toString"
            | "valueOf"
            | "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "toLocaleString"
            | "constructor"
    )
}

fn string_property(prop: &str, line: u32) -> Result<Ty, String> {
    match prop {
        "length" => Ok(Ty::Number),
        "trim" | "trimStart" | "trimEnd" | "trimLeft" | "trimRight" | "slice" | "substring"
        | "substr" | "toLowerCase" | "toUpperCase" | "toLocaleLowerCase" | "toLocaleUpperCase"
        | "replace" | "replaceAll" | "padStart" | "padEnd" | "repeat" | "charAt" | "concat"
        | "normalize" | "at" | "toString" | "valueOf" => Ok(Ty::func_returning(Ty::String)),
        "split" => Ok(Ty::func_returning(Ty::Array(Box::new(Ty::String)))),
        "includes" | "startsWith" | "endsWith" => Ok(Ty::func_returning(Ty::Bool)),
        "indexOf" | "lastIndexOf" | "search" | "charCodeAt" | "codePointAt" | "localeCompare" => {
            Ok(Ty::func_returning(Ty::Number))
        }
        "match" | "matchAll" => Ok(Ty::any_func()),
        p if is_object_proto(p) => Ok(Ty::any_func()),
        _ => Err(format!(
            "TypeError at line {line}: property '{prop}' does not exist on type string"
        )),
    }
}

fn array_property(elem: &Ty, prop: &str, line: u32) -> Result<Ty, String> {
    match prop {
        "length" => Ok(Ty::Number),
        "join" | "toString" | "toLocaleString" => Ok(Ty::func_returning(Ty::String)),
        "includes" | "some" | "every" => Ok(Ty::func_returning(Ty::Bool)),
        "indexOf" | "lastIndexOf" | "findIndex" | "findLastIndex" | "push" | "unshift" => {
            Ok(Ty::func_returning(Ty::Number))
        }
        "pop" | "shift" | "at" | "find" | "findLast" => Ok(Ty::func_returning(Ty::union(vec![
            elem.clone(),
            Ty::Undefined,
        ]))),
        "slice" | "filter" | "concat" | "reverse" | "toReversed" | "sort" | "toSorted"
        | "splice" | "toSpliced" | "fill" | "copyWithin" | "with" => {
            Ok(Ty::func_returning(Ty::Array(Box::new(elem.clone()))))
        }
        "forEach" => Ok(Ty::func_returning(Ty::Undefined)),
        "map" | "flatMap" | "reduce" | "reduceRight" | "flat" | "entries" | "keys" | "values" => {
            Ok(Ty::any_func())
        }
        p if is_object_proto(p) => Ok(Ty::any_func()),
        _ => Err(format!(
            "TypeError at line {line}: property '{prop}' does not exist on type {}[]",
            elem.describe()
        )),
    }
}

fn number_property(prop: &str, line: u32) -> Result<Ty, String> {
    match prop {
        "toFixed" | "toExponential" | "toPrecision" | "toString" | "toLocaleString" => {
            Ok(Ty::func_returning(Ty::String))
        }
        "valueOf" => Ok(Ty::func_returning(Ty::Number)),
        p if is_object_proto(p) => Ok(Ty::any_func()),
        _ => Err(format!(
            "TypeError at line {line}: property '{prop}' does not exist on type number"
        )),
    }
}

fn bool_property(prop: &str, line: u32) -> Result<Ty, String> {
    match prop {
        "toString" => Ok(Ty::func_returning(Ty::String)),
        "valueOf" => Ok(Ty::func_returning(Ty::Bool)),
        p if is_object_proto(p) => Ok(Ty::any_func()),
        _ => Err(format!(
            "TypeError at line {line}: property '{prop}' does not exist on type boolean"
        )),
    }
}

#[derive(Clone, Debug, PartialEq)]
enum TokKind {
    Ident(Box<str>),
    Str(Box<str>),
    Int(i64),
    Float,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Dot,
    OptDot,
    Spread,
    Comma,
    Colon,
    Semi,
    Question,
    Nullish,
    Arrow,
    Eq,
    EqEq,
    EqEqEq,
    Bang,
    BangEq,
    BangEqEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Amp,
    AmpAmp,
    Pipe,
    PipePipe,
    Plus,
    Minus,
    PlusPlus,
    MinusMinus,
    Star,
    Slash,
    Percent,
    AssignOp,
    Template(Vec<Vec<Tok>>),
    Regex,
    Eof,
}

#[derive(Clone, Debug, PartialEq)]
struct Tok {
    kind: TokKind,
    line: u32,
}

struct Lexer<'a> {
    bytes: &'a [u8],
    pos: usize,
    line: u32,
}

impl<'a> Lexer<'a> {
    const fn new(src: &'a str) -> Self {
        Self {
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, off: usize) -> Option<u8> {
        self.bytes.get(self.pos.saturating_add(off)).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        if b == b'\n' {
            self.line = self.line.saturating_add(1);
        }
        Some(b)
    }

    fn tokenize(mut self) -> Vec<Tok> {
        let mut out = Vec::with_capacity(self.bytes.len() / 4 + 8);
        self.lex_until(&mut out, false);
        out.push(Tok {
            kind: TokKind::Eof,
            line: self.line,
        });
        out
    }

    fn lex_until(&mut self, out: &mut Vec<Tok>, stop_at_rbrace: bool) {
        let mut brace_depth: u32 = 0;
        let mut regex_allowed = true;
        while let Some(b) = self.peek() {
            match b {
                b' ' | b'\t' | b'\r' | b'\n' => {
                    self.bump();
                }
                b'/' if self.peek_at(1) == Some(b'/') => {
                    while let Some(c) = self.bump() {
                        if c == b'\n' {
                            break;
                        }
                    }
                }
                b'/' if self.peek_at(1) == Some(b'*') => {
                    self.bump();
                    self.bump();
                    while let Some(c) = self.bump() {
                        if c == b'*' && self.peek() == Some(b'/') {
                            self.bump();
                            break;
                        }
                    }
                }
                b'/' if regex_allowed => {
                    let line = self.line;
                    self.bump();
                    let mut in_class = false;
                    while let Some(c) = self.bump() {
                        if c == b'\\' {
                            self.bump();
                        } else if c == b'[' {
                            in_class = true;
                        } else if c == b']' {
                            in_class = false;
                        } else if c == b'/' && !in_class {
                            break;
                        } else if c == b'\n' {
                            break;
                        }
                    }
                    while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                        self.bump();
                    }
                    out.push(Tok {
                        kind: TokKind::Regex,
                        line,
                    });
                    regex_allowed = false;
                }
                b'\'' | b'"' => {
                    let line = self.line;
                    let s = self.scan_string(b);
                    out.push(Tok {
                        kind: TokKind::Str(s.into_boxed_str()),
                        line,
                    });
                    regex_allowed = false;
                }
                b'`' => {
                    let line = self.line;
                    let exprs = self.scan_template();
                    out.push(Tok {
                        kind: TokKind::Template(exprs),
                        line,
                    });
                    regex_allowed = false;
                }
                b'0'..=b'9' => {
                    let line = self.line;
                    let kind = self.scan_number();
                    out.push(Tok { kind, line });
                    regex_allowed = false;
                }
                c if is_ident_start(c) => {
                    let line = self.line;
                    let start = self.pos;
                    while self.peek().is_some_and(is_ident_continue) {
                        self.bump();
                    }
                    let text = std::str::from_utf8(self.bytes.get(start..self.pos).unwrap_or(b""))
                        .unwrap_or("");
                    regex_allowed = matches!(
                        text,
                        "return"
                            | "throw"
                            | "case"
                            | "typeof"
                            | "void"
                            | "delete"
                            | "in"
                            | "of"
                            | "instanceof"
                            | "new"
                            | "await"
                            | "yield"
                            | "else"
                    );
                    out.push(Tok {
                        kind: TokKind::Ident(text.into()),
                        line,
                    });
                }
                b'{' => {
                    let line = self.line;
                    self.bump();
                    brace_depth = brace_depth.saturating_add(1);
                    out.push(Tok {
                        kind: TokKind::LBrace,
                        line,
                    });
                    regex_allowed = true;
                }
                b'}' => {
                    let line = self.line;
                    self.bump();
                    if stop_at_rbrace && brace_depth == 0 {
                        return;
                    }
                    brace_depth = brace_depth.saturating_sub(1);
                    out.push(Tok {
                        kind: TokKind::RBrace,
                        line,
                    });
                    regex_allowed = true;
                }
                _ => {
                    let line = self.line;
                    let kind = self.scan_punct();
                    regex_allowed = !matches!(kind, TokKind::RParen | TokKind::RBracket);
                    out.push(Tok { kind, line });
                }
            }
        }
    }

    fn scan_string(&mut self, quote: u8) -> String {
        self.bump();
        let mut s = String::new();
        while let Some(c) = self.bump() {
            if c == quote {
                break;
            }
            if c == b'\\' {
                if let Some(esc) = self.bump() {
                    match esc {
                        b'n' => s.push('\n'),
                        b'r' => s.push('\r'),
                        b't' => s.push('\t'),
                        other => s.push(other as char),
                    }
                }
            } else {
                s.push(c as char);
            }
        }
        s
    }

    fn scan_template(&mut self) -> Vec<Vec<Tok>> {
        self.bump();
        let mut exprs = Vec::new();
        while let Some(c) = self.bump() {
            if c == b'`' {
                break;
            }
            if c == b'\\' {
                self.bump();
            } else if c == b'$' && self.peek() == Some(b'{') {
                self.bump();
                let mut inner = Vec::new();
                self.lex_until(&mut inner, true);
                inner.push(Tok {
                    kind: TokKind::Eof,
                    line: self.line,
                });
                exprs.push(inner);
            }
        }
        exprs
    }

    fn scan_number(&mut self) -> TokKind {
        let start = self.pos;
        let mut is_float = false;
        if self.peek() == Some(b'0')
            && matches!(
                self.peek_at(1),
                Some(b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
            )
        {
            self.bump();
            self.bump();
            while self
                .peek()
                .is_some_and(|c| c.is_ascii_hexdigit() || c == b'_')
            {
                self.bump();
            }
            if self.peek() == Some(b'n') {
                self.bump();
            }
            return TokKind::Int(0);
        }
        while self.peek().is_some_and(|c| c.is_ascii_digit() || c == b'_') {
            self.bump();
        }
        if self.peek() == Some(b'.') && self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) {
            is_float = true;
            self.bump();
            while self.peek().is_some_and(|c| c.is_ascii_digit() || c == b'_') {
                self.bump();
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.bump();
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.bump();
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit() || c == b'_') {
                self.bump();
            }
        }
        if self.peek() == Some(b'n') {
            self.bump();
            return TokKind::Int(0);
        }
        if is_float {
            TokKind::Float
        } else {
            let raw =
                std::str::from_utf8(self.bytes.get(start..self.pos).unwrap_or(b"")).unwrap_or("0");
            let parsed = raw.replace('_', "").parse::<i64>().unwrap_or(0);
            TokKind::Int(parsed)
        }
    }

    fn scan_punct(&mut self) -> TokKind {
        let Some(b) = self.bump() else {
            return TokKind::Eof;
        };
        match b {
            b'(' => TokKind::LParen,
            b')' => TokKind::RParen,
            b'[' => TokKind::LBracket,
            b']' => TokKind::RBracket,
            b',' => TokKind::Comma,
            b':' => TokKind::Colon,
            b';' => TokKind::Semi,
            b'.' => {
                if self.peek() == Some(b'.') && self.peek_at(1) == Some(b'.') {
                    self.bump();
                    self.bump();
                    TokKind::Spread
                } else {
                    TokKind::Dot
                }
            }
            b'?' => {
                if self.peek() == Some(b'.') && !self.peek_at(1).is_some_and(|c| c.is_ascii_digit())
                {
                    self.bump();
                    TokKind::OptDot
                } else if self.peek() == Some(b'?') {
                    self.bump();
                    if self.peek() == Some(b'=') {
                        self.bump();
                        TokKind::AssignOp
                    } else {
                        TokKind::Nullish
                    }
                } else {
                    TokKind::Question
                }
            }
            b'=' => {
                if self.peek() == Some(b'>') {
                    self.bump();
                    TokKind::Arrow
                } else if self.peek() == Some(b'=') {
                    self.bump();
                    if self.peek() == Some(b'=') {
                        self.bump();
                        TokKind::EqEqEq
                    } else {
                        TokKind::EqEq
                    }
                } else {
                    TokKind::Eq
                }
            }
            b'!' => {
                if self.peek() == Some(b'=') {
                    self.bump();
                    if self.peek() == Some(b'=') {
                        self.bump();
                        TokKind::BangEqEq
                    } else {
                        TokKind::BangEq
                    }
                } else {
                    TokKind::Bang
                }
            }
            b'<' => {
                if self.peek() == Some(b'=') {
                    self.bump();
                    TokKind::LtEq
                } else if self.peek() == Some(b'<') {
                    self.bump();
                    if self.peek() == Some(b'=') {
                        self.bump();
                        TokKind::AssignOp
                    } else {
                        TokKind::Lt
                    }
                } else {
                    TokKind::Lt
                }
            }
            b'>' => {
                if self.peek() == Some(b'=') {
                    self.bump();
                    TokKind::GtEq
                } else {
                    TokKind::Gt
                }
            }
            b'&' => {
                if self.peek() == Some(b'&') {
                    self.bump();
                    if self.peek() == Some(b'=') {
                        self.bump();
                        TokKind::AssignOp
                    } else {
                        TokKind::AmpAmp
                    }
                } else if self.peek() == Some(b'=') {
                    self.bump();
                    TokKind::AssignOp
                } else {
                    TokKind::Amp
                }
            }
            b'|' => {
                if self.peek() == Some(b'|') {
                    self.bump();
                    if self.peek() == Some(b'=') {
                        self.bump();
                        TokKind::AssignOp
                    } else {
                        TokKind::PipePipe
                    }
                } else if self.peek() == Some(b'=') {
                    self.bump();
                    TokKind::AssignOp
                } else {
                    TokKind::Pipe
                }
            }
            b'+' => {
                if self.peek() == Some(b'=') {
                    self.bump();
                    TokKind::AssignOp
                } else if self.peek() == Some(b'+') {
                    self.bump();
                    TokKind::PlusPlus
                } else {
                    TokKind::Plus
                }
            }
            b'-' => {
                if self.peek() == Some(b'=') {
                    self.bump();
                    TokKind::AssignOp
                } else if self.peek() == Some(b'-') {
                    self.bump();
                    TokKind::MinusMinus
                } else {
                    TokKind::Minus
                }
            }
            b'*' => {
                if self.peek() == Some(b'*') {
                    self.bump();
                }
                if self.peek() == Some(b'=') {
                    self.bump();
                    TokKind::AssignOp
                } else {
                    TokKind::Star
                }
            }
            b'/' => {
                if self.peek() == Some(b'=') {
                    self.bump();
                    TokKind::AssignOp
                } else {
                    TokKind::Slash
                }
            }
            b'%' => {
                if self.peek() == Some(b'=') {
                    self.bump();
                    TokKind::AssignOp
                } else {
                    TokKind::Percent
                }
            }
            _ => TokKind::Percent,
        }
    }
}

#[inline]
const fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

#[inline]
const fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

#[derive(Clone)]
struct Binding {
    name: Box<str>,
    ty: Ty,
    explicit: bool,
}

struct Checker<'a> {
    toks: Vec<Tok>,
    pos: usize,
    tools: &'a CellTools,
    scopes: Vec<Vec<Binding>>,
    type_aliases: Vec<(Box<str>, Ty)>,
    return_stack: Vec<Option<Ty>>,
}

impl<'a> Checker<'a> {
    fn new(toks: Vec<Tok>, tools: &'a CellTools) -> Self {
        let mut root = Vec::with_capacity(24);
        root.push(Binding {
            name: "ALL_TOOLS".into(),
            ty: Ty::Array(Box::new(Ty::Object(ObjTy {
                props: vec![
                    PropTy {
                        name: "name".into(),
                        ty: Ty::String,
                        optional: false,
                    },
                    PropTy {
                        name: "description".into(),
                        ty: Ty::String,
                        optional: false,
                    },
                ],
                additional: AdditionalTy::Deny,
                closed: true,
            }))),
            explicit: true,
        });
        for name in [
            "text",
            "image",
            "audio",
            "generatedImage",
            "store",
            "load",
            "copy",
            "notify",
            "exit",
            "yield_control",
            "setTimeout",
            "clearTimeout",
            "require",
            "fetch",
            "structuredClone",
        ] {
            root.push(Binding {
                name: name.into(),
                ty: Ty::any_func(),
                explicit: false,
            });
        }
        Self {
            toks,
            pos: 0,
            tools,
            scopes: vec![root],
            type_aliases: Vec::new(),
            return_stack: Vec::new(),
        }
    }

    fn peek(&self) -> &TokKind {
        self.toks.get(self.pos).map_or(&TokKind::Eof, |t| &t.kind)
    }

    fn peek_at(&self, off: usize) -> &TokKind {
        self.toks
            .get(self.pos.saturating_add(off))
            .map_or(&TokKind::Eof, |t| &t.kind)
    }

    fn line(&self) -> u32 {
        self.toks.get(self.pos).map_or(1, |t| t.line)
    }

    fn bump(&mut self) -> Tok {
        if let Some(tok) = self.toks.get(self.pos) {
            self.pos += 1;
            tok.clone()
        } else {
            Tok {
                kind: TokKind::Eof,
                line: self.line(),
            }
        }
    }

    fn is_ident(&self, expected: &str) -> bool {
        matches!(self.peek(), TokKind::Ident(s) if s.as_ref() == expected)
    }

    fn eat(&mut self, kind: &TokKind) -> bool {
        if self.peek() == kind {
            self.bump();
            true
        } else {
            false
        }
    }

    fn push_scope(&mut self) {
        self.scopes.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        if self.scopes.len() > 1 {
            self.scopes.pop();
        }
    }

    fn define(&mut self, name: &str, ty: Ty, explicit: bool) {
        if let Some(scope) = self.scopes.last_mut() {
            if let Some(existing) = scope.iter_mut().find(|b| b.name.as_ref() == name) {
                existing.ty = ty;
                existing.explicit = explicit;
            } else {
                scope.push(Binding {
                    name: name.into(),
                    ty,
                    explicit,
                });
            }
        }
    }

    fn lookup(&self, name: &str) -> Option<&Binding> {
        for scope in self.scopes.iter().rev() {
            if let Some(b) = scope.iter().find(|b| b.name.as_ref() == name) {
                return Some(b);
            }
        }
        None
    }

    fn lookup_mut(&mut self, name: &str) -> Option<&mut Binding> {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(b) = scope.iter_mut().find(|b| b.name.as_ref() == name) {
                return Some(b);
            }
        }
        None
    }

    fn lookup_type_alias(&self, name: &str) -> Option<Ty> {
        self.type_aliases
            .iter()
            .rev()
            .find(|(n, _)| n.as_ref() == name)
            .map(|(_, t)| t.clone())
    }

    fn check_program(&mut self) -> Result<(), String> {
        while !matches!(self.peek(), TokKind::Eof) {
            let start = self.pos;
            self.check_stmt(0)?;
            if self.pos == start {
                self.bump();
            }
        }
        Ok(())
    }

    fn check_stmt(&mut self, depth: u32) -> Result<(), String> {
        if depth >= MAX_DEPTH {
            self.bump();
            return Ok(());
        }
        match self.peek() {
            TokKind::Semi => {
                self.bump();
                Ok(())
            }
            TokKind::LBrace => self.check_block(depth + 1),
            TokKind::Ident(kw) => match kw.as_ref() {
                "export" => {
                    self.bump();
                    if self.is_ident("default") {
                        self.bump();
                    }
                    self.check_stmt(depth + 1)
                }
                "import" => {
                    self.skip_to_stmt_end();
                    Ok(())
                }
                "type" if matches!(self.peek_at(1), TokKind::Ident(_)) => {
                    self.parse_type_alias(depth + 1)
                }
                "interface" if matches!(self.peek_at(1), TokKind::Ident(_)) => {
                    self.parse_interface(depth + 1)
                }
                "enum" | "declare" | "namespace" => {
                    self.skip_decl_or_block();
                    Ok(())
                }
                "const" | "let" | "var" => self.check_var_decl(depth + 1),
                "async" if matches!(self.peek_at(1), TokKind::Ident(s) if s.as_ref() == "function") =>
                {
                    self.bump();
                    self.check_fn_decl(true, depth + 1)
                }
                "function" => self.check_fn_decl(false, depth + 1),
                "if" => self.check_if(depth + 1),
                "for" => self.check_for(depth + 1),
                "while" => {
                    self.bump();
                    if self.eat(&TokKind::LParen) {
                        self.check_expr(depth + 1)?;
                        self.eat(&TokKind::RParen);
                    }
                    self.check_stmt(depth + 1)
                }
                "do" => {
                    self.bump();
                    self.check_stmt(depth + 1)?;
                    if self.is_ident("while") {
                        self.bump();
                        if self.eat(&TokKind::LParen) {
                            self.check_expr(depth + 1)?;
                            self.eat(&TokKind::RParen);
                        }
                    }
                    self.eat(&TokKind::Semi);
                    Ok(())
                }
                "try" => self.check_try(depth + 1),
                "switch" => self.check_switch(depth + 1),
                "return" => {
                    let line = self.line();
                    self.bump();
                    if matches!(self.peek(), TokKind::Semi | TokKind::RBrace | TokKind::Eof) {
                        self.eat(&TokKind::Semi);
                        return Ok(());
                    }
                    let val_ty = self.check_expr(depth + 1)?;
                    if let Some(Some(expected)) = self.return_stack.last()
                        && !val_ty.is_assignable_to(expected, 0)
                    {
                        return Err(format!(
                            "TypeError at line {line}: return type '{}' is not assignable to '{}'",
                            val_ty.describe(),
                            expected.describe()
                        ));
                    }
                    self.eat(&TokKind::Semi);
                    Ok(())
                }
                "throw" => {
                    self.bump();
                    self.check_expr(depth + 1)?;
                    self.eat(&TokKind::Semi);
                    Ok(())
                }
                "break" | "continue" => {
                    self.bump();
                    if matches!(self.peek(), TokKind::Ident(_)) {
                        self.bump();
                    }
                    self.eat(&TokKind::Semi);
                    Ok(())
                }
                "class" => {
                    self.skip_decl_or_block();
                    Ok(())
                }
                _ => {
                    if matches!(self.peek_at(1), TokKind::Colon) {
                        self.bump();
                        self.bump();
                        return self.check_stmt(depth + 1);
                    }
                    self.check_expr(depth + 1)?;
                    self.eat(&TokKind::Semi);
                    Ok(())
                }
            },
            _ => {
                self.check_expr(depth + 1)?;
                self.eat(&TokKind::Semi);
                Ok(())
            }
        }
    }

    fn check_block(&mut self, depth: u32) -> Result<(), String> {
        self.eat(&TokKind::LBrace);
        self.push_scope();
        while !matches!(self.peek(), TokKind::RBrace | TokKind::Eof) {
            let start = self.pos;
            let res = self.check_stmt(depth + 1);
            if res.is_err() {
                self.pop_scope();
                return res;
            }
            if self.pos == start {
                self.bump();
            }
        }
        self.eat(&TokKind::RBrace);
        self.pop_scope();
        Ok(())
    }

    fn parse_type_alias(&mut self, depth: u32) -> Result<(), String> {
        self.bump();
        let name = match self.bump().kind {
            TokKind::Ident(s) => s,
            _ => return Ok(()),
        };
        self.skip_type_params();
        if self.eat(&TokKind::Eq) {
            let ty = self.parse_type_expr(depth + 1);
            self.type_aliases.push((name, ty));
        }
        self.eat(&TokKind::Semi);
        Ok(())
    }

    fn parse_interface(&mut self, depth: u32) -> Result<(), String> {
        self.bump();
        let name = match self.bump().kind {
            TokKind::Ident(s) => s,
            _ => return Ok(()),
        };
        self.skip_type_params();
        if self.is_ident("extends") {
            self.bump();
            while !matches!(self.peek(), TokKind::LBrace | TokKind::Eof) {
                self.bump();
            }
        }
        let ty = self.parse_object_type(depth + 1);
        self.type_aliases.push((name, ty));
        Ok(())
    }

    fn check_var_decl(&mut self, depth: u32) -> Result<(), String> {
        self.bump();
        loop {
            match self.peek() {
                TokKind::LBrace => {
                    let line = self.line();
                    let bindings = self.parse_object_pattern();
                    let ann = if self.eat(&TokKind::Colon) {
                        Some(self.parse_type_expr(depth + 1))
                    } else {
                        None
                    };
                    let init_ty = if self.eat(&TokKind::Eq) {
                        self.check_expr(depth + 1)?
                    } else {
                        Ty::Any
                    };
                    let src_ty = ann.unwrap_or(init_ty);
                    for (prop_key, local_name) in bindings {
                        let prop_ty = src_ty.property(&prop_key, false, line)?;
                        self.define(&local_name, prop_ty, false);
                    }
                }
                TokKind::LBracket => {
                    let names = self.parse_array_pattern();
                    let ann = if self.eat(&TokKind::Colon) {
                        Some(self.parse_type_expr(depth + 1))
                    } else {
                        None
                    };
                    let init_ty = if self.eat(&TokKind::Eq) {
                        self.check_expr(depth + 1)?
                    } else {
                        Ty::Any
                    };
                    let src_ty = ann.unwrap_or(init_ty);
                    for (idx, local_name) in names.into_iter().enumerate() {
                        if let Some(local) = local_name {
                            let elem_ty = match &src_ty {
                                Ty::Tuple(elems) => elems.get(idx).cloned().unwrap_or(Ty::Any),
                                Ty::Array(elem) => elem.as_ref().clone(),
                                _ => Ty::Any,
                            };
                            self.define(&local, elem_ty, false);
                        }
                    }
                }
                TokKind::Ident(_) => {
                    let tok = self.bump();
                    let name = match tok.kind {
                        TokKind::Ident(s) => s,
                        _ => break,
                    };
                    let ann = if self.eat(&TokKind::Colon) {
                        Some(self.parse_type_expr(depth + 1))
                    } else {
                        None
                    };
                    let init_ty = if self.eat(&TokKind::Eq) {
                        Some(self.check_expr(depth + 1)?)
                    } else {
                        None
                    };
                    match (ann, init_ty) {
                        (Some(expected), Some(actual)) => {
                            if !actual.is_assignable_to(&expected, 0) {
                                return Err(format!(
                                    "TypeError at line {}: type '{}' is not assignable to type '{}'",
                                    tok.line,
                                    actual.describe(),
                                    expected.describe()
                                ));
                            }
                            self.define(&name, expected, true);
                        }
                        (Some(expected), None) => {
                            self.define(&name, expected, true);
                        }
                        (None, Some(actual)) => {
                            self.define(&name, actual, false);
                        }
                        (None, None) => {
                            self.define(&name, Ty::Any, false);
                        }
                    }
                }
                _ => break,
            }
            if !self.eat(&TokKind::Comma) {
                break;
            }
        }
        self.eat(&TokKind::Semi);
        Ok(())
    }

    fn parse_object_pattern(&mut self) -> Vec<(Box<str>, Box<str>)> {
        let mut out = Vec::new();
        self.eat(&TokKind::LBrace);
        while !matches!(self.peek(), TokKind::RBrace | TokKind::Eof) {
            if self.eat(&TokKind::Spread) {
                if let TokKind::Ident(rest) = self.bump().kind {
                    self.define(&rest, Ty::Any, false);
                }
                self.eat(&TokKind::Comma);
                continue;
            }
            let key = match self.bump().kind {
                TokKind::Ident(s) | TokKind::Str(s) => s,
                _ => {
                    self.eat(&TokKind::Comma);
                    continue;
                }
            };
            let local = if self.eat(&TokKind::Colon) {
                match self.peek() {
                    TokKind::Ident(_) => match self.bump().kind {
                        TokKind::Ident(s) => s,
                        _ => key.clone(),
                    },
                    TokKind::LBrace | TokKind::LBracket => {
                        self.skip_balanced();
                        key.clone()
                    }
                    _ => key.clone(),
                }
            } else {
                key.clone()
            };
            if self.eat(&TokKind::Eq) {
                self.skip_default_expr();
            }
            out.push((key, local));
            self.eat(&TokKind::Comma);
        }
        self.eat(&TokKind::RBrace);
        out
    }

    fn parse_array_pattern(&mut self) -> Vec<Option<Box<str>>> {
        let mut out = Vec::new();
        self.eat(&TokKind::LBracket);
        while !matches!(self.peek(), TokKind::RBracket | TokKind::Eof) {
            if self.eat(&TokKind::Comma) {
                out.push(None);
                continue;
            }
            if self.eat(&TokKind::Spread) {
                if let TokKind::Ident(rest) = self.bump().kind {
                    self.define(&rest, Ty::Array(Box::new(Ty::Any)), false);
                }
                self.eat(&TokKind::Comma);
                continue;
            }
            match self.peek() {
                TokKind::Ident(_) => {
                    if let TokKind::Ident(s) = self.bump().kind {
                        if self.eat(&TokKind::Eq) {
                            self.skip_default_expr();
                        }
                        out.push(Some(s));
                    }
                }
                TokKind::LBrace | TokKind::LBracket => {
                    self.skip_balanced();
                    if self.eat(&TokKind::Eq) {
                        self.skip_default_expr();
                    }
                    out.push(None);
                }
                _ => {
                    self.bump();
                }
            }
            self.eat(&TokKind::Comma);
        }
        self.eat(&TokKind::RBracket);
        out
    }

    fn check_fn_decl(&mut self, is_async: bool, depth: u32) -> Result<(), String> {
        self.bump();
        let name = if let TokKind::Ident(_) = self.peek() {
            match self.bump().kind {
                TokKind::Ident(s) => Some(s),
                _ => None,
            }
        } else {
            None
        };
        self.skip_type_params();
        let params = self.parse_fn_params(depth + 1);
        let ret_ann = if self.eat(&TokKind::Colon) {
            Some(self.parse_type_expr(depth + 1))
        } else {
            None
        };
        let fn_ret = match &ret_ann {
            Some(r) => r.clone(),
            None if is_async => Ty::Promise(Box::new(Ty::Any)),
            None => Ty::Any,
        };
        if let Some(fn_name) = name {
            self.define(
                &fn_name,
                Ty::Func(FuncTy {
                    params: params.clone(),
                    ret: Box::new(fn_ret),
                }),
                true,
            );
        }
        let body_expected = ret_ann.map(|r| if is_async { r.unwrap_promise() } else { r });
        self.push_scope();
        for (p_name, p_ty, _) in params {
            let explicit = !matches!(p_ty, Ty::Any);
            self.define(&p_name, p_ty, explicit);
        }
        self.return_stack.push(body_expected);
        let res = if matches!(self.peek(), TokKind::LBrace) {
            self.check_block(depth + 1)
        } else {
            Ok(())
        };
        self.return_stack.pop();
        self.pop_scope();
        res
    }

    fn parse_fn_params(&mut self, depth: u32) -> Vec<(Box<str>, Ty, bool)> {
        let mut params = Vec::new();
        self.eat(&TokKind::LParen);
        while !matches!(self.peek(), TokKind::RParen | TokKind::Eof) {
            let _is_rest = self.eat(&TokKind::Spread);
            match self.peek() {
                TokKind::Ident(_) => {
                    let name = match self.bump().kind {
                        TokKind::Ident(s) => s,
                        _ => break,
                    };
                    let optional = self.eat(&TokKind::Question);
                    let ty = if self.eat(&TokKind::Colon) {
                        self.parse_type_expr(depth + 1)
                    } else {
                        Ty::Any
                    };
                    let has_default = if self.eat(&TokKind::Eq) {
                        self.skip_default_expr();
                        true
                    } else {
                        false
                    };
                    params.push((name, ty, optional || has_default));
                }
                TokKind::LBrace | TokKind::LBracket => {
                    self.skip_balanced();
                    let optional = self.eat(&TokKind::Question);
                    let ty = if self.eat(&TokKind::Colon) {
                        self.parse_type_expr(depth + 1)
                    } else {
                        Ty::Any
                    };
                    if self.eat(&TokKind::Eq) {
                        self.skip_default_expr();
                    }
                    params.push(("_".into(), ty, optional));
                }
                _ => {
                    self.bump();
                }
            }
            if !self.eat(&TokKind::Comma) {
                break;
            }
        }
        self.eat(&TokKind::RParen);
        params
    }

    fn check_if(&mut self, depth: u32) -> Result<(), String> {
        self.bump();
        let mut guards = (Vec::new(), Vec::new());
        if self.eat(&TokKind::LParen) {
            let cond_start = self.pos;
            self.check_expr(depth + 1)?;
            let cond_end = self.pos;
            guards = self.extract_type_guards(cond_start, cond_end);
            self.eat(&TokKind::RParen);
        }
        if !guards.0.is_empty() {
            self.push_scope();
            for (name, ty) in &guards.0 {
                self.define(name, ty.clone(), true);
            }
            let res = self.check_stmt(depth + 1);
            self.pop_scope();
            res?;
        } else {
            self.check_stmt(depth + 1)?;
        }
        if self.is_ident("else") {
            self.bump();
            if !guards.1.is_empty() {
                self.push_scope();
                for (name, ty) in &guards.1 {
                    self.define(name, ty.clone(), true);
                }
                let res = self.check_stmt(depth + 1);
                self.pop_scope();
                res?;
            } else {
                self.check_stmt(depth + 1)?;
            }
        }
        Ok(())
    }

    fn extract_type_guards(&self, start: usize, end: usize) -> GuardPair {
        let slice = self.toks.get(start..end).unwrap_or(&[]);
        let slice = strip_outer_parens(slice);
        if slice.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let parts = split_top_level_and(slice);
        if parts.len() > 1 {
            let mut then_guards = Vec::new();
            for part in parts {
                let (t, _) = self.extract_single_guard(strip_outer_parens(part));
                then_guards.extend(t);
            }
            return (then_guards, Vec::new());
        }
        self.extract_single_guard(slice)
    }

    fn extract_single_guard(&self, slice: &[Tok]) -> GuardPair {
        if slice.len() == 4 {
            if matches!(&slice[0].kind, TokKind::Ident(s) if s.as_ref() == "typeof")
                && let TokKind::Ident(name) = &slice[1].kind
                && let TokKind::Str(tag) = &slice[3].kind
            {
                if matches!(slice[2].kind, TokKind::EqEqEq | TokKind::EqEq) {
                    return self.build_typeof_guard(name, tag, false);
                }
                if matches!(slice[2].kind, TokKind::BangEqEq | TokKind::BangEq) {
                    return self.build_typeof_guard(name, tag, true);
                }
            }
            if let TokKind::Str(tag) = &slice[0].kind
                && matches!(&slice[2].kind, TokKind::Ident(s) if s.as_ref() == "typeof")
                && let TokKind::Ident(name) = &slice[3].kind
            {
                if matches!(slice[1].kind, TokKind::EqEqEq | TokKind::EqEq) {
                    return self.build_typeof_guard(name, tag, false);
                }
                if matches!(slice[1].kind, TokKind::BangEqEq | TokKind::BangEq) {
                    return self.build_typeof_guard(name, tag, true);
                }
            }
        }
        let (negated, rest) = if matches!(slice.first().map(|t| &t.kind), Some(TokKind::Bang)) {
            (true, strip_outer_parens(&slice[1..]))
        } else {
            (false, slice)
        };
        if rest.len() == 6
            && matches!(&rest[0].kind, TokKind::Ident(s) if s.as_ref() == "Array")
            && matches!(rest[1].kind, TokKind::Dot)
            && matches!(&rest[2].kind, TokKind::Ident(s) if s.as_ref() == "isArray")
            && matches!(rest[3].kind, TokKind::LParen)
            && let TokKind::Ident(name) = &rest[4].kind
            && matches!(rest[5].kind, TokKind::RParen)
        {
            let existing = self.lookup(name).map(|b| &b.ty);
            let narrowed = narrow_is_array(existing);
            let mut then_g = vec![(Box::<str>::from(name.as_ref()), narrowed)];
            let mut else_g = exclude_array(existing)
                .map(|t| vec![(name.clone(), t)])
                .unwrap_or_default();
            if negated {
                std::mem::swap(&mut then_g, &mut else_g);
            }
            return (then_g, else_g);
        }
        (Vec::new(), Vec::new())
    }

    fn build_typeof_guard(&self, name: &str, tag: &str, negated: bool) -> GuardPair {
        let existing = self.lookup(name).map(|b| &b.ty);
        let Some(narrowed) = narrow_typeof(tag, existing) else {
            return (Vec::new(), Vec::new());
        };
        let mut then_g = vec![(Box::<str>::from(name.as_ref()), narrowed)];
        let mut else_g = exclude_typeof(tag, existing)
            .map(|t| vec![(Box::<str>::from(name.as_ref()), t)])
            .unwrap_or_default();
        if negated {
            std::mem::swap(&mut then_g, &mut else_g);
        }
        (then_g, else_g)
    }

    fn check_for(&mut self, depth: u32) -> Result<(), String> {
        self.bump();
        if self.is_ident("await") {
            self.bump();
        }
        self.push_scope();
        if self.eat(&TokKind::LParen) {
            let mut loop_var: Option<Box<str>> = None;
            let mut init_done = false;
            if matches!(self.peek(), TokKind::Ident(k) if matches!(k.as_ref(), "const" | "let" | "var"))
            {
                self.bump();
                if let TokKind::Ident(name) = self.peek().clone() {
                    if matches!(self.peek_at(1), TokKind::Ident(kw) if matches!(kw.as_ref(), "of" | "in"))
                    {
                        self.bump();
                        loop_var = Some(name);
                    } else {
                        self.pos = self.pos.saturating_sub(1);
                        self.check_var_decl(depth + 1)?;
                        init_done = true;
                    }
                } else {
                    self.skip_until_in_of_or_semi();
                }
            }
            if self.is_ident("of") {
                self.bump();
                let iter_ty = self.check_expr(depth + 1)?;
                if let Some(var) = loop_var {
                    let elem_ty = match iter_ty {
                        Ty::Array(e) => *e,
                        Ty::Tuple(elems) => Ty::union(elems.into_vec()),
                        Ty::String | Ty::StrLit(_) => Ty::String,
                        _ => Ty::Any,
                    };
                    self.define(&var, elem_ty, false);
                }
            } else if self.is_ident("in") {
                self.bump();
                self.check_expr(depth + 1)?;
                if let Some(var) = loop_var {
                    self.define(&var, Ty::String, false);
                }
            } else {
                if !init_done {
                    if !matches!(self.peek(), TokKind::Semi | TokKind::RParen) {
                        let _ = self.check_expr(depth + 1)?;
                    }
                    self.eat(&TokKind::Semi);
                }
                if !matches!(self.peek(), TokKind::Semi | TokKind::RParen) {
                    let _ = self.check_expr(depth + 1)?;
                }
                self.eat(&TokKind::Semi);
                if !matches!(self.peek(), TokKind::RParen) {
                    let _ = self.check_expr(depth + 1)?;
                }
            }
            self.eat(&TokKind::RParen);
        }
        let res = self.check_stmt(depth + 1);
        self.pop_scope();
        res
    }

    fn check_try(&mut self, depth: u32) -> Result<(), String> {
        self.bump();
        self.check_block(depth + 1)?;
        if self.is_ident("catch") {
            self.bump();
            self.push_scope();
            if self.eat(&TokKind::LParen) {
                if let TokKind::Ident(err_name) = self.bump().kind {
                    self.define(&err_name, Ty::Any, false);
                }
                if self.eat(&TokKind::Colon) {
                    let _ = self.parse_type_expr(depth + 1);
                }
                self.eat(&TokKind::RParen);
            }
            let res = self.check_block(depth + 1);
            self.pop_scope();
            res?;
        }
        if self.is_ident("finally") {
            self.bump();
            self.check_block(depth + 1)?;
        }
        Ok(())
    }

    fn check_switch(&mut self, depth: u32) -> Result<(), String> {
        self.bump();
        if self.eat(&TokKind::LParen) {
            self.check_expr(depth + 1)?;
            self.eat(&TokKind::RParen);
        }
        if self.eat(&TokKind::LBrace) {
            self.push_scope();
            while !matches!(self.peek(), TokKind::RBrace | TokKind::Eof) {
                if self.is_ident("case") {
                    self.bump();
                    self.check_expr(depth + 1)?;
                    self.eat(&TokKind::Colon);
                } else if self.is_ident("default") {
                    self.bump();
                    self.eat(&TokKind::Colon);
                } else {
                    let start = self.pos;
                    self.check_stmt(depth + 1)?;
                    if self.pos == start {
                        self.bump();
                    }
                }
            }
            self.eat(&TokKind::RBrace);
            self.pop_scope();
        }
        Ok(())
    }

    fn check_expr(&mut self, depth: u32) -> Result<Ty, String> {
        self.check_assign(depth)
    }

    fn check_assign(&mut self, depth: u32) -> Result<Ty, String> {
        if depth >= MAX_DEPTH {
            return Ok(Ty::Any);
        }
        let target_ident = if let TokKind::Ident(name) = self.peek().clone()
            && matches!(self.peek_at(1), TokKind::Eq | TokKind::AssignOp)
        {
            Some((name, self.line()))
        } else {
            None
        };
        let target_prop = if let TokKind::Ident(name) = self.peek().clone()
            && matches!(self.peek_at(1), TokKind::Dot)
            && let TokKind::Ident(prop) = self.peek_at(2).clone()
            && matches!(self.peek_at(3), TokKind::Eq)
        {
            Some((name, prop))
        } else if let TokKind::Ident(name) = self.peek().clone()
            && matches!(self.peek_at(1), TokKind::LBracket)
            && let TokKind::Str(prop) = self.peek_at(2).clone()
            && matches!(self.peek_at(3), TokKind::RBracket)
            && matches!(self.peek_at(4), TokKind::Eq)
        {
            Some((name, prop))
        } else {
            None
        };
        let lhs = self.check_ternary(depth + 1)?;
        if self.eat(&TokKind::Eq) {
            let rhs = self.check_assign(depth + 1)?;
            if let Some((name, line)) = target_ident
                && let Some(binding) = self.lookup(&name)
                && binding.explicit
                && !rhs.is_assignable_to(&binding.ty, 0)
            {
                return Err(format!(
                    "TypeError at line {line}: type '{}' is not assignable to '{}' (variable '{name}')",
                    rhs.describe(),
                    binding.ty.describe()
                ));
            }
            if let Some((name, prop)) = target_prop
                && let Some(binding) = self.lookup_mut(&name)
                && !binding.explicit
                && let Ty::Object(obj) = &mut binding.ty
            {
                if let Some(existing) = obj
                    .props
                    .iter_mut()
                    .find(|p| p.name.as_ref() == prop.as_ref())
                {
                    existing.ty = Ty::union(vec![existing.ty.clone(), rhs.clone()]);
                } else {
                    obj.props.push(PropTy {
                        name: prop,
                        ty: rhs.clone(),
                        optional: true,
                    });
                }
            }
            return Ok(rhs);
        }
        if self.eat(&TokKind::AssignOp) {
            let _ = self.check_assign(depth + 1)?;
            return Ok(lhs);
        }
        Ok(lhs)
    }

    fn check_ternary(&mut self, depth: u32) -> Result<Ty, String> {
        let cond_start = self.pos;
        let cond = self.check_binary(depth + 1, 0)?;
        let cond_end = self.pos;
        if self.eat(&TokKind::Question) {
            let (then_guards, else_guards) = self.extract_type_guards(cond_start, cond_end);
            let then_ty = if !then_guards.is_empty() {
                self.push_scope();
                for (name, ty) in &then_guards {
                    self.define(name, ty.clone(), true);
                }
                let res = self.check_expr(depth + 1);
                self.pop_scope();
                res?
            } else {
                self.check_expr(depth + 1)?
            };
            if self.eat(&TokKind::Colon) {
                let else_ty = if !else_guards.is_empty() {
                    self.push_scope();
                    for (name, ty) in &else_guards {
                        self.define(name, ty.clone(), true);
                    }
                    let res = self.check_expr(depth + 1);
                    self.pop_scope();
                    res?
                } else {
                    self.check_expr(depth + 1)?
                };
                return Ok(Ty::union(vec![then_ty, else_ty]));
            }
            return Ok(then_ty);
        }
        Ok(cond)
    }

    fn check_binary(&mut self, depth: u32, min_prec: u8) -> Result<Ty, String> {
        if depth >= MAX_DEPTH {
            return Ok(Ty::Any);
        }
        let lhs_start = self.pos;
        let mut lhs = self.check_unary(depth + 1)?;
        loop {
            if self.is_ident("as") && min_prec <= 12 {
                self.bump();
                if self.is_ident("const") {
                    self.bump();
                } else {
                    lhs = self.parse_type_expr(depth + 1);
                }
                continue;
            }
            if self.is_ident("satisfies") && min_prec <= 12 {
                let line = self.line();
                self.bump();
                let target = self.parse_type_expr(depth + 1);
                if !lhs.is_assignable_to(&target, 0) {
                    return Err(format!(
                        "TypeError at line {line}: type '{}' does not satisfy '{}'",
                        lhs.describe(),
                        target.describe()
                    ));
                }
                continue;
            }
            let Some((prec, kind)) = binary_prec(self.peek()) else {
                break;
            };
            if prec < min_prec {
                break;
            }
            let op_pos = self.pos;
            self.bump();
            let rhs = if matches!(kind, BinOp::LogicalAnd) {
                let (then_guards, _) = self.extract_type_guards(lhs_start, op_pos);
                if !then_guards.is_empty() {
                    self.push_scope();
                    for (name, ty) in &then_guards {
                        self.define(name, ty.clone(), true);
                    }
                    let res = self.check_binary(depth + 1, prec + 1);
                    self.pop_scope();
                    res?
                } else {
                    self.check_binary(depth + 1, prec + 1)?
                }
            } else {
                self.check_binary(depth + 1, prec + 1)?
            };
            lhs = match kind {
                BinOp::LogicalOr => Ty::union(vec![lhs.strip_nullish(), rhs]),
                BinOp::Nullish => Ty::union(vec![lhs.strip_nullish(), rhs]),
                BinOp::LogicalAnd => rhs,
                BinOp::Comparison => Ty::Bool,
                BinOp::Add => {
                    if matches!(lhs, Ty::String | Ty::StrLit(_))
                        || matches!(rhs, Ty::String | Ty::StrLit(_))
                    {
                        Ty::String
                    } else if matches!(lhs, Ty::Int) && matches!(rhs, Ty::Int) {
                        Ty::Int
                    } else if matches!(lhs, Ty::Number | Ty::Int)
                        && matches!(rhs, Ty::Number | Ty::Int)
                    {
                        Ty::Number
                    } else {
                        Ty::Any
                    }
                }
                BinOp::Arith => Ty::Number,
            };
        }
        Ok(lhs)
    }

    fn check_unary(&mut self, depth: u32) -> Result<Ty, String> {
        if depth >= MAX_DEPTH {
            return Ok(Ty::Any);
        }
        if self.is_ident("await") {
            self.bump();
            let inner = self.check_unary(depth + 1)?;
            return Ok(inner.unwrap_promise());
        }
        if self.is_ident("typeof") {
            self.bump();
            let _ = self.check_unary(depth + 1)?;
            return Ok(Ty::String);
        }
        if self.is_ident("void") {
            self.bump();
            let _ = self.check_unary(depth + 1)?;
            return Ok(Ty::Undefined);
        }
        if self.is_ident("delete") {
            self.bump();
            let _ = self.check_unary(depth + 1)?;
            return Ok(Ty::Bool);
        }
        if self.is_ident("new") {
            self.bump();
            let _ = self.check_postfix(depth + 1)?;
            return Ok(Ty::Any);
        }
        match self.peek() {
            TokKind::Bang => {
                self.bump();
                let _ = self.check_unary(depth + 1)?;
                Ok(Ty::Bool)
            }
            TokKind::Plus | TokKind::Minus | TokKind::PlusPlus | TokKind::MinusMinus => {
                self.bump();
                let t = self.check_unary(depth + 1)?;
                Ok(if matches!(t, Ty::Int) {
                    Ty::Int
                } else {
                    Ty::Number
                })
            }
            _ => self.check_postfix(depth + 1),
        }
    }

    fn check_postfix(&mut self, depth: u32) -> Result<Ty, String> {
        if depth >= MAX_DEPTH {
            return Ok(Ty::Any);
        }
        if self.is_ident("tools")
            && matches!(self.peek_at(1), TokKind::Dot)
            && let TokKind::Ident(method) = self.peek_at(2).clone()
            && matches!(self.peek_at(3), TokKind::LParen)
            && self.lookup("tools").is_none()
        {
            let line = self.line();
            self.bump();
            self.bump();
            self.bump();
            let ty = self.check_tool_call(&method, line, depth + 1)?;
            return self.check_postfix_tail(ty, depth + 1);
        }

        if self.is_ident("Promise")
            && matches!(self.peek_at(1), TokKind::Dot)
            && let TokKind::Ident(method) = self.peek_at(2).clone()
            && matches!(method.as_ref(), "all" | "allSettled")
            && matches!(self.peek_at(3), TokKind::LParen)
        {
            self.bump();
            self.bump();
            self.bump();
            let ty = self.check_promise_all(&method, depth + 1)?;
            return self.check_postfix_tail(ty, depth + 1);
        }

        let base = self.check_primary(depth + 1)?;
        self.check_postfix_tail(base, depth + 1)
    }

    fn check_tool_call(&mut self, method: &str, line: u32, depth: u32) -> Result<Ty, String> {
        self.eat(&TokKind::LParen);
        let arg_ty = if matches!(self.peek(), TokKind::RParen) {
            None
        } else {
            let first = self.check_expr(depth + 1)?;
            while self.eat(&TokKind::Comma) {
                if matches!(self.peek(), TokKind::RParen) {
                    break;
                }
                let _ = self.check_expr(depth + 1)?;
            }
            Some(first)
        };
        self.eat(&TokKind::RParen);

        if let Some((schema, is_function)) = self.tools.schema_for(method) {
            match &arg_ty {
                Some(ty) => {
                    ty.check_against_schema(schema, true, 0).map_err(|e| {
                        format!("Invalid arguments for tools.{method}(...) at line {line}: {e}")
                    })?;
                }
                None => {
                    let empty = if is_function {
                        Ty::Object(ObjTy {
                            props: Vec::new(),
                            additional: AdditionalTy::Deny,
                            closed: true,
                        })
                    } else {
                        Ty::Null
                    };
                    empty.check_against_schema(schema, true, 0).map_err(|e| {
                        format!("Invalid arguments for tools.{method}() at line {line}: {e}")
                    })?;
                }
            }
        }

        let out_ty = self
            .tools
            .output_schema_for(method)
            .map_or(Ty::Any, |s| Ty::from_schema(s, true, 0));
        Ok(Ty::Promise(Box::new(out_ty)))
    }

    fn check_promise_all(&mut self, method: &str, depth: u32) -> Result<Ty, String> {
        self.eat(&TokKind::LParen);
        let arg_ty = if matches!(self.peek(), TokKind::RParen) {
            Ty::Any
        } else {
            let t = self.check_expr(depth + 1)?;
            while self.eat(&TokKind::Comma) {
                if matches!(self.peek(), TokKind::RParen) {
                    break;
                }
                let _ = self.check_expr(depth + 1)?;
            }
            t
        };
        self.eat(&TokKind::RParen);

        if method == "all" {
            let resolved = match arg_ty {
                Ty::Tuple(elems) => {
                    let unwrapped: Vec<Ty> = elems.iter().map(Ty::unwrap_promise).collect();
                    Ty::Tuple(unwrapped.into_boxed_slice())
                }
                Ty::Array(elem) => Ty::Array(Box::new(elem.unwrap_promise())),
                _ => Ty::Array(Box::new(Ty::Any)),
            };
            Ok(Ty::Promise(Box::new(resolved)))
        } else {
            let settled_elem = |inner: Ty| {
                Ty::Object(ObjTy {
                    props: vec![
                        PropTy {
                            name: "status".into(),
                            ty: Ty::union(vec![
                                Ty::StrLit("fulfilled".into()),
                                Ty::StrLit("rejected".into()),
                            ]),
                            optional: false,
                        },
                        PropTy {
                            name: "value".into(),
                            ty: inner,
                            optional: true,
                        },
                        PropTy {
                            name: "reason".into(),
                            ty: Ty::Any,
                            optional: true,
                        },
                    ],
                    additional: AdditionalTy::Deny,
                    closed: true,
                })
            };
            let resolved = match arg_ty {
                Ty::Tuple(elems) => {
                    let mapped: Vec<Ty> = elems
                        .iter()
                        .map(|e| settled_elem(e.unwrap_promise()))
                        .collect();
                    Ty::Tuple(mapped.into_boxed_slice())
                }
                Ty::Array(elem) => Ty::Array(Box::new(settled_elem(elem.unwrap_promise()))),
                _ => Ty::Array(Box::new(settled_elem(Ty::Any))),
            };
            Ok(Ty::Promise(Box::new(resolved)))
        }
    }

    fn check_postfix_tail(&mut self, mut ty: Ty, depth: u32) -> Result<Ty, String> {
        loop {
            match self.peek() {
                TokKind::Dot | TokKind::OptDot => {
                    let optional_chain = matches!(self.peek(), TokKind::OptDot);
                    let line = self.line();
                    self.bump();
                    let prop = match self.bump().kind {
                        TokKind::Ident(s) => s,
                        _ => {
                            ty = Ty::Any;
                            continue;
                        }
                    };
                    if matches!(self.peek(), TokKind::LParen)
                        && matches!(
                            prop.as_ref(),
                            "map" | "flatMap" | "filter" | "find" | "forEach" | "some" | "every"
                        )
                        && let Some(elem_ty) = array_elem_type(&ty)
                    {
                        ty = self.check_array_callback(&prop, &elem_ty, depth + 1)?;
                        continue;
                    }
                    if !optional_chain
                        && matches!(self.peek(), TokKind::Eq)
                        && matches!(ty, Ty::Object(_))
                    {
                        ty = Ty::Any;
                        continue;
                    }
                    ty = ty.property(&prop, optional_chain, line)?;
                }
                TokKind::LBracket => {
                    let line = self.line();
                    self.bump();
                    let key_tok = self.peek().clone();
                    let idx_ty = self.check_expr(depth + 1)?;
                    self.eat(&TokKind::RBracket);
                    ty = match (&ty, &key_tok, idx_ty) {
                        (Ty::Tuple(elems), TokKind::Int(i), _) if *i >= 0 => {
                            elems.get(*i as usize).cloned().unwrap_or(Ty::Undefined)
                        }
                        (Ty::Array(elem), _, _) => elem.as_ref().clone(),
                        (Ty::Tuple(elems), _, _) => Ty::union(elems.to_vec()),
                        (Ty::Object(_), TokKind::Str(k), _) => {
                            if matches!(self.peek(), TokKind::Eq) {
                                Ty::Any
                            } else {
                                ty.property(k, false, line)?
                            }
                        }
                        (Ty::String | Ty::StrLit(_), _, _) => Ty::String,
                        _ => Ty::Any,
                    };
                }
                TokKind::LParen => {
                    let line = self.line();
                    let args = self.check_call_args(depth + 1)?;
                    ty = match ty {
                        Ty::Func(func) => {
                            for (arg, (p_name, p_ty, _)) in args.iter().zip(func.params.iter()) {
                                if !arg.is_assignable_to(p_ty, 0) {
                                    return Err(format!(
                                        "TypeError at line {line}: argument for '{p_name}' of type '{}' is not assignable to '{}'",
                                        arg.describe(),
                                        p_ty.describe()
                                    ));
                                }
                            }
                            *func.ret
                        }
                        _ => Ty::Any,
                    };
                }
                TokKind::Bang if !matches!(self.peek_at(1), TokKind::Eq | TokKind::EqEq) => {
                    self.bump();
                    ty = ty.strip_nullish();
                }
                TokKind::PlusPlus | TokKind::MinusMinus => {
                    self.bump();
                    ty = if matches!(ty, Ty::Int) {
                        Ty::Int
                    } else {
                        Ty::Number
                    };
                }
                _ => break,
            }
        }
        Ok(ty)
    }

    fn check_array_callback(
        &mut self,
        method: &str,
        elem_ty: &Ty,
        depth: u32,
    ) -> Result<Ty, String> {
        self.eat(&TokKind::LParen);
        let mut cb_ret = Ty::Any;
        if !matches!(self.peek(), TokKind::RParen) {
            if let Some(ret) = self.try_check_arrow(Some(elem_ty.clone()), depth + 1)? {
                cb_ret = ret;
            } else {
                let _ = self.check_expr(depth + 1)?;
            }
            while self.eat(&TokKind::Comma) {
                if matches!(self.peek(), TokKind::RParen) {
                    break;
                }
                let _ = self.check_expr(depth + 1)?;
            }
        }
        self.eat(&TokKind::RParen);
        Ok(match method {
            "map" => Ty::Array(Box::new(cb_ret)),
            "flatMap" => match cb_ret {
                Ty::Array(inner) => Ty::Array(inner),
                other => Ty::Array(Box::new(other)),
            },
            "filter" => Ty::Array(Box::new(elem_ty.clone())),
            "find" => Ty::union(vec![elem_ty.clone(), Ty::Undefined]),
            "some" | "every" => Ty::Bool,
            "forEach" => Ty::Undefined,
            _ => Ty::Any,
        })
    }

    fn check_call_args(&mut self, depth: u32) -> Result<Vec<Ty>, String> {
        let mut args = Vec::new();
        self.eat(&TokKind::LParen);
        while !matches!(self.peek(), TokKind::RParen | TokKind::Eof) {
            let _ = self.eat(&TokKind::Spread);
            args.push(self.check_expr(depth + 1)?);
            if !self.eat(&TokKind::Comma) {
                break;
            }
        }
        self.eat(&TokKind::RParen);
        Ok(args)
    }

    fn check_primary(&mut self, depth: u32) -> Result<Ty, String> {
        if depth >= MAX_DEPTH {
            return Ok(Ty::Any);
        }
        if let Some(ret) = self.try_check_arrow(None, depth + 1)? {
            return Ok(Ty::func_returning(ret));
        }
        match self.peek().clone() {
            TokKind::Int(_) => {
                self.bump();
                Ok(Ty::Int)
            }
            TokKind::Float => {
                self.bump();
                Ok(Ty::Number)
            }
            TokKind::Str(s) => {
                self.bump();
                Ok(Ty::StrLit(s))
            }
            TokKind::Regex => {
                self.bump();
                Ok(Ty::Any)
            }
            TokKind::Template(exprs) => {
                self.bump();
                for sub_toks in exprs {
                    let mut sub = Checker {
                        toks: sub_toks,
                        pos: 0,
                        tools: self.tools,
                        scopes: self.scopes.clone(),
                        type_aliases: self.type_aliases.clone(),
                        return_stack: Vec::new(),
                    };
                    let _ = sub.check_expr(depth + 1)?;
                }
                Ok(Ty::String)
            }
            TokKind::LParen => {
                self.bump();
                let inner = self.check_expr(depth + 1)?;
                self.eat(&TokKind::RParen);
                Ok(inner)
            }
            TokKind::LBracket => self.check_array_lit(depth + 1),
            TokKind::LBrace => self.check_object_lit(depth + 1),
            TokKind::Ident(name) => match name.as_ref() {
                "true" | "false" => {
                    self.bump();
                    Ok(Ty::Bool)
                }
                "null" => {
                    self.bump();
                    Ok(Ty::Null)
                }
                "undefined" => {
                    self.bump();
                    Ok(Ty::Undefined)
                }
                "async" if matches!(self.peek_at(1), TokKind::Ident(s) if s.as_ref() == "function") =>
                {
                    self.bump();
                    self.check_fn_decl(true, depth + 1)?;
                    Ok(Ty::any_func())
                }
                "function" => {
                    self.check_fn_decl(false, depth + 1)?;
                    Ok(Ty::any_func())
                }
                "class" => {
                    self.skip_decl_or_block();
                    Ok(Ty::Any)
                }
                _ => {
                    self.bump();
                    if let Some(binding) = self.lookup(&name) {
                        Ok(binding.ty.clone())
                    } else {
                        Ok(Ty::Any)
                    }
                }
            },
            _ => {
                self.bump();
                Ok(Ty::Any)
            }
        }
    }

    fn try_check_arrow(
        &mut self,
        inferred_first_param: Option<Ty>,
        depth: u32,
    ) -> Result<Option<Ty>, String> {
        let save = self.pos;
        let is_async = if self.is_ident("async") {
            self.bump();
            true
        } else {
            false
        };

        let mut params: Vec<(Box<str>, Ty)> = Vec::new();
        let matched = if let TokKind::Ident(name) = self.peek().clone()
            && matches!(self.peek_at(1), TokKind::Arrow)
        {
            self.bump();
            self.bump();
            params.push((name, inferred_first_param.unwrap_or(Ty::Any)));
            true
        } else if matches!(self.peek(), TokKind::LParen) && self.looks_like_arrow_params() {
            let parsed = self.parse_fn_params(depth + 1);
            let _ret_ann = if self.eat(&TokKind::Colon) {
                Some(self.parse_type_expr(depth + 1))
            } else {
                None
            };
            if self.eat(&TokKind::Arrow) {
                for (idx, (name, ty, _)) in parsed.into_iter().enumerate() {
                    let final_ty = if idx == 0 && matches!(ty, Ty::Any) {
                        inferred_first_param.clone().unwrap_or(Ty::Any)
                    } else {
                        ty
                    };
                    params.push((name, final_ty));
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        if !matched {
            self.pos = save;
            return Ok(None);
        }

        self.push_scope();
        for (name, ty) in params {
            let explicit = !matches!(ty, Ty::Any);
            self.define(&name, ty, explicit);
        }
        let body_ty = if matches!(self.peek(), TokKind::LBrace) {
            self.return_stack.push(None);
            let res = self.check_block(depth + 1);
            self.return_stack.pop();
            self.pop_scope();
            res?;
            Ty::Any
        } else {
            let res = self.check_expr(depth + 1);
            self.pop_scope();
            res?
        };
        let final_ty = if is_async {
            Ty::Promise(Box::new(body_ty))
        } else {
            body_ty
        };
        Ok(Some(final_ty))
    }

    fn looks_like_arrow_params(&self) -> bool {
        let mut i = self.pos;
        if !matches!(self.toks.get(i).map(|t| &t.kind), Some(TokKind::LParen)) {
            return false;
        }
        let mut depth: u32 = 0;
        while let Some(tok) = self.toks.get(i) {
            match tok.kind {
                TokKind::LParen => depth += 1,
                TokKind::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                TokKind::Eof => return false,
                _ => {}
            }
            i += 1;
        }
        if matches!(self.toks.get(i).map(|t| &t.kind), Some(TokKind::Arrow)) {
            return true;
        }
        if matches!(self.toks.get(i).map(|t| &t.kind), Some(TokKind::Colon)) {
            let mut j = i + 1;
            let mut angle: u32 = 0;
            let mut paren: u32 = 0;
            let mut brace: u32 = 0;
            while let Some(tok) = self.toks.get(j) {
                match tok.kind {
                    TokKind::Arrow if angle == 0 && paren == 0 && brace == 0 => return true,
                    TokKind::Semi | TokKind::Eof => return false,
                    TokKind::Lt => angle += 1,
                    TokKind::Gt => angle = angle.saturating_sub(1),
                    TokKind::LParen => paren += 1,
                    TokKind::RParen => paren = paren.saturating_sub(1),
                    TokKind::LBrace => brace += 1,
                    TokKind::RBrace => brace = brace.saturating_sub(1),
                    _ => {}
                }
                j += 1;
            }
        }
        false
    }

    fn check_array_lit(&mut self, depth: u32) -> Result<Ty, String> {
        self.eat(&TokKind::LBracket);
        let mut elems = Vec::new();
        let mut has_spread = false;
        while !matches!(self.peek(), TokKind::RBracket | TokKind::Eof) {
            if self.eat(&TokKind::Spread) {
                has_spread = true;
                let spread_ty = self.check_expr(depth + 1)?;
                match spread_ty {
                    Ty::Array(e) => elems.push(*e),
                    Ty::Tuple(ts) => elems.extend(ts.into_vec()),
                    _ => elems.push(Ty::Any),
                }
            } else {
                elems.push(self.check_expr(depth + 1)?);
            }
            if !self.eat(&TokKind::Comma) {
                break;
            }
        }
        self.eat(&TokKind::RBracket);
        if !has_spread && elems.len() <= 16 {
            Ok(Ty::Tuple(elems.into_boxed_slice()))
        } else {
            Ok(Ty::Array(Box::new(Ty::union(elems))))
        }
    }

    fn check_object_lit(&mut self, depth: u32) -> Result<Ty, String> {
        self.eat(&TokKind::LBrace);
        let mut props = Vec::new();
        let mut closed = true;
        while !matches!(self.peek(), TokKind::RBrace | TokKind::Eof) {
            if self.eat(&TokKind::Spread) {
                let spread_ty = self.check_expr(depth + 1)?;
                if let Ty::Object(spread_obj) = spread_ty {
                    for sp in spread_obj.props {
                        if let Some(existing) =
                            props.iter_mut().find(|p: &&mut PropTy| p.name == sp.name)
                        {
                            existing.ty = sp.ty;
                        } else {
                            props.push(sp);
                        }
                    }
                    if !spread_obj.closed {
                        closed = false;
                    }
                } else {
                    closed = false;
                }
                if !self.eat(&TokKind::Comma) {
                    break;
                }
                continue;
            }
            if matches!(self.peek(), TokKind::LBracket) {
                closed = false;
                self.bump();
                let _ = self.check_expr(depth + 1)?;
                self.eat(&TokKind::RBracket);
                if self.eat(&TokKind::Colon) {
                    let _ = self.check_expr(depth + 1)?;
                }
                if !self.eat(&TokKind::Comma) {
                    break;
                }
                continue;
            }
            let key = match self.peek().clone() {
                TokKind::Ident(s) | TokKind::Str(s) => {
                    self.bump();
                    s
                }
                TokKind::Int(n) => {
                    self.bump();
                    n.to_string().into_boxed_str()
                }
                _ => {
                    self.bump();
                    continue;
                }
            };
            let val_ty = if self.eat(&TokKind::Colon) {
                self.check_expr(depth + 1)?
            } else if matches!(self.peek(), TokKind::LParen) {
                let _ = self.parse_fn_params(depth + 1);
                if matches!(self.peek(), TokKind::LBrace) {
                    self.check_block(depth + 1)?;
                }
                Ty::any_func()
            } else {
                self.lookup(&key).map_or(Ty::Any, |b| b.ty.clone())
            };
            props.push(PropTy {
                name: key,
                ty: val_ty,
                optional: false,
            });
            if !self.eat(&TokKind::Comma) {
                break;
            }
        }
        self.eat(&TokKind::RBrace);
        if props.is_empty() {
            closed = false;
        }
        Ok(Ty::Object(ObjTy {
            props,
            additional: if closed {
                AdditionalTy::Deny
            } else {
                AdditionalTy::AllowAny
            },
            closed,
        }))
    }

    fn parse_type_expr(&mut self, depth: u32) -> Ty {
        if depth >= MAX_DEPTH {
            return Ty::Any;
        }
        self.eat(&TokKind::Pipe);
        let mut arms = vec![self.parse_type_intersection(depth + 1)];
        while self.eat(&TokKind::Pipe) {
            arms.push(self.parse_type_intersection(depth + 1));
        }
        Ty::union(arms)
    }

    fn parse_type_intersection(&mut self, depth: u32) -> Ty {
        let mut ty = self.parse_type_postfix(depth + 1);
        while self.eat(&TokKind::Amp) {
            let rhs = self.parse_type_postfix(depth + 1);
            ty = match (ty, rhs) {
                (Ty::Object(mut a), Ty::Object(b)) => {
                    for p in b.props {
                        if let Some(ex) = a.props.iter_mut().find(|x| x.name == p.name) {
                            ex.ty = p.ty;
                        } else {
                            a.props.push(p);
                        }
                    }
                    a.closed = a.closed && b.closed;
                    Ty::Object(a)
                }
                _ => Ty::Any,
            };
        }
        ty
    }

    fn parse_type_postfix(&mut self, depth: u32) -> Ty {
        let mut ty = self.parse_type_primary(depth + 1);
        while matches!(self.peek(), TokKind::LBracket)
            && matches!(self.peek_at(1), TokKind::RBracket)
        {
            self.bump();
            self.bump();
            ty = Ty::Array(Box::new(ty));
        }
        ty
    }

    fn parse_type_primary(&mut self, depth: u32) -> Ty {
        if depth >= MAX_DEPTH {
            return Ty::Any;
        }
        match self.peek().clone() {
            TokKind::Str(s) => {
                self.bump();
                Ty::StrLit(s)
            }
            TokKind::Int(_) => {
                self.bump();
                Ty::Int
            }
            TokKind::Float => {
                self.bump();
                Ty::Number
            }
            TokKind::LBrace => self.parse_object_type(depth + 1),
            TokKind::LBracket => {
                self.bump();
                let mut elems = Vec::new();
                while !matches!(self.peek(), TokKind::RBracket | TokKind::Eof) {
                    elems.push(self.parse_type_expr(depth + 1));
                    if !self.eat(&TokKind::Comma) {
                        break;
                    }
                }
                self.eat(&TokKind::RBracket);
                Ty::Tuple(elems.into_boxed_slice())
            }
            TokKind::LParen => {
                self.bump();
                let inner = self.parse_type_expr(depth + 1);
                self.eat(&TokKind::RParen);
                if self.eat(&TokKind::Arrow) {
                    let ret = self.parse_type_expr(depth + 1);
                    return Ty::func_returning(ret);
                }
                inner
            }
            TokKind::Ident(name) => {
                self.bump();
                match name.as_ref() {
                    "any" | "unknown" | "never" | "object" => Ty::Any,
                    "null" => Ty::Null,
                    "undefined" | "void" => Ty::Undefined,
                    "boolean" | "true" | "false" => Ty::Bool,
                    "number" => Ty::Number,
                    "string" => Ty::String,
                    "Array" | "ReadonlyArray" => {
                        let args = self.parse_type_args(depth + 1);
                        Ty::Array(Box::new(args.into_iter().next().unwrap_or(Ty::Any)))
                    }
                    "Promise" => {
                        let args = self.parse_type_args(depth + 1);
                        Ty::Promise(Box::new(args.into_iter().next().unwrap_or(Ty::Any)))
                    }
                    "Record" => {
                        let args = self.parse_type_args(depth + 1);
                        let val_ty = args.into_iter().nth(1).unwrap_or(Ty::Any);
                        Ty::Object(ObjTy {
                            props: Vec::new(),
                            additional: AdditionalTy::Typed(Box::new(val_ty)),
                            closed: false,
                        })
                    }
                    "readonly" => self.parse_type_postfix(depth + 1),
                    "keyof" | "typeof" => {
                        self.bump();
                        Ty::Any
                    }
                    other => {
                        let _ = self.parse_type_args(depth + 1);
                        self.lookup_type_alias(other).unwrap_or(Ty::Any)
                    }
                }
            }
            _ => {
                self.bump();
                Ty::Any
            }
        }
    }

    fn parse_object_type(&mut self, depth: u32) -> Ty {
        self.eat(&TokKind::LBrace);
        let mut props = Vec::new();
        let mut additional = AdditionalTy::Deny;
        let mut closed = true;
        while !matches!(self.peek(), TokKind::RBrace | TokKind::Eof) {
            if self.is_ident("readonly") {
                self.bump();
            }
            if matches!(self.peek(), TokKind::LBracket) {
                self.skip_balanced();
                if self.eat(&TokKind::Colon) {
                    let val_ty = self.parse_type_expr(depth + 1);
                    additional = if matches!(val_ty, Ty::Any) {
                        AdditionalTy::AllowAny
                    } else {
                        AdditionalTy::Typed(Box::new(val_ty))
                    };
                    closed = false;
                }
                let _ = self.eat(&TokKind::Semi) || self.eat(&TokKind::Comma);
                continue;
            }
            let key = match self.peek().clone() {
                TokKind::Ident(s) | TokKind::Str(s) => {
                    self.bump();
                    s
                }
                _ => {
                    self.bump();
                    continue;
                }
            };
            let optional = self.eat(&TokKind::Question);
            let prop_ty = if self.eat(&TokKind::Colon) {
                self.parse_type_expr(depth + 1)
            } else if matches!(self.peek(), TokKind::LParen) {
                let _ = self.parse_fn_params(depth + 1);
                let ret = if self.eat(&TokKind::Colon) {
                    self.parse_type_expr(depth + 1)
                } else {
                    Ty::Any
                };
                Ty::func_returning(ret)
            } else {
                Ty::Any
            };
            props.push(PropTy {
                name: key,
                ty: prop_ty,
                optional,
            });
            let _ = self.eat(&TokKind::Semi) || self.eat(&TokKind::Comma);
        }
        self.eat(&TokKind::RBrace);
        Ty::Object(ObjTy {
            props,
            additional,
            closed,
        })
    }

    fn parse_type_args(&mut self, depth: u32) -> Vec<Ty> {
        let mut out = Vec::new();
        if !self.eat(&TokKind::Lt) {
            return out;
        }
        while !matches!(self.peek(), TokKind::Gt | TokKind::Eof) {
            out.push(self.parse_type_expr(depth + 1));
            if !self.eat(&TokKind::Comma) {
                break;
            }
        }
        self.eat(&TokKind::Gt);
        out
    }

    fn skip_type_params(&mut self) {
        if !self.eat(&TokKind::Lt) {
            return;
        }
        let mut depth: u32 = 1;
        while depth > 0 && !matches!(self.peek(), TokKind::Eof) {
            match self.bump().kind {
                TokKind::Lt => depth += 1,
                TokKind::Gt => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }

    fn skip_balanced(&mut self) {
        let open = match self.peek() {
            TokKind::LBrace => (TokKind::LBrace, TokKind::RBrace),
            TokKind::LBracket => (TokKind::LBracket, TokKind::RBracket),
            TokKind::LParen => (TokKind::LParen, TokKind::RParen),
            _ => return,
        };
        let mut depth: u32 = 0;
        while !matches!(self.peek(), TokKind::Eof) {
            let k = self.bump().kind;
            if k == open.0 {
                depth += 1;
            } else if k == open.1 {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
        }
    }

    fn skip_default_expr(&mut self) {
        let mut paren: u32 = 0;
        let mut brace: u32 = 0;
        let mut bracket: u32 = 0;
        while !matches!(self.peek(), TokKind::Eof) {
            match self.peek() {
                TokKind::Comma | TokKind::RParen | TokKind::RBrace | TokKind::RBracket
                    if paren == 0 && brace == 0 && bracket == 0 =>
                {
                    break;
                }
                TokKind::LParen => {
                    paren += 1;
                    self.bump();
                }
                TokKind::RParen => {
                    paren = paren.saturating_sub(1);
                    self.bump();
                }
                TokKind::LBrace => {
                    brace += 1;
                    self.bump();
                }
                TokKind::RBrace => {
                    brace = brace.saturating_sub(1);
                    self.bump();
                }
                TokKind::LBracket => {
                    bracket += 1;
                    self.bump();
                }
                TokKind::RBracket => {
                    bracket = bracket.saturating_sub(1);
                    self.bump();
                }
                _ => {
                    self.bump();
                }
            }
        }
    }

    fn skip_to_stmt_end(&mut self) {
        let mut brace: u32 = 0;
        while !matches!(self.peek(), TokKind::Eof) {
            match self.bump().kind {
                TokKind::LBrace => brace += 1,
                TokKind::RBrace => {
                    brace = brace.saturating_sub(1);
                    if brace == 0 {
                        break;
                    }
                }
                TokKind::Semi if brace == 0 => break,
                _ => {}
            }
        }
    }

    fn skip_decl_or_block(&mut self) {
        while !matches!(self.peek(), TokKind::LBrace | TokKind::Semi | TokKind::Eof) {
            self.bump();
        }
        if matches!(self.peek(), TokKind::LBrace) {
            self.skip_balanced();
        } else {
            self.eat(&TokKind::Semi);
        }
    }

    fn skip_until_in_of_or_semi(&mut self) {
        while !matches!(self.peek(), TokKind::Semi | TokKind::RParen | TokKind::Eof) {
            if self.is_ident("of") || self.is_ident("in") {
                break;
            }
            self.bump();
        }
    }
}

enum BinOp {
    LogicalOr,
    Nullish,
    LogicalAnd,
    Comparison,
    Add,
    Arith,
}

fn binary_prec(kind: &TokKind) -> Option<(u8, BinOp)> {
    match kind {
        TokKind::Nullish => Some((1, BinOp::Nullish)),
        TokKind::PipePipe => Some((2, BinOp::LogicalOr)),
        TokKind::AmpAmp => Some((3, BinOp::LogicalAnd)),
        TokKind::EqEq | TokKind::EqEqEq | TokKind::BangEq | TokKind::BangEqEq => {
            Some((6, BinOp::Comparison))
        }
        TokKind::Lt | TokKind::LtEq | TokKind::Gt | TokKind::GtEq => Some((7, BinOp::Comparison)),
        TokKind::Ident(s) if matches!(s.as_ref(), "in" | "instanceof") => {
            Some((7, BinOp::Comparison))
        }
        TokKind::Plus => Some((9, BinOp::Add)),
        TokKind::Minus => Some((9, BinOp::Arith)),
        TokKind::Star | TokKind::Slash | TokKind::Percent => Some((10, BinOp::Arith)),
        _ => None,
    }
}

fn array_elem_type(ty: &Ty) -> Option<Ty> {
    match ty {
        Ty::Array(elem) => Some(elem.as_ref().clone()),
        Ty::Tuple(elems) => Some(Ty::union(elems.to_vec())),
        _ => None,
    }
}

pub fn typecheck_source(source: &str, tools: &CellTools) -> Result<(), String> {
    let toks = Lexer::new(source).tokenize();
    let mut checker = Checker::new(toks, tools);
    checker.check_program()
}

type GuardPair = (Vec<(Box<str>, Ty)>, Vec<(Box<str>, Ty)>);

fn strip_outer_parens(mut slice: &[Tok]) -> &[Tok] {
    while slice.len() >= 2
        && matches!(slice.first().map(|t| &t.kind), Some(TokKind::LParen))
        && matches!(slice.last().map(|t| &t.kind), Some(TokKind::RParen))
    {
        let mut depth = 0i32;
        let mut wraps_all = true;
        for (i, tok) in slice.iter().enumerate() {
            match tok.kind {
                TokKind::LParen => depth += 1,
                TokKind::RParen => {
                    depth -= 1;
                    if depth == 0 && i + 1 < slice.len() {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if wraps_all && depth == 0 {
            slice = &slice[1..slice.len() - 1];
        } else {
            break;
        }
    }
    slice
}

fn split_top_level_and(slice: &[Tok]) -> Vec<&[Tok]> {
    let mut parts = Vec::new();
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    let mut start = 0usize;
    for (i, tok) in slice.iter().enumerate() {
        match tok.kind {
            TokKind::LParen => paren += 1,
            TokKind::RParen => paren -= 1,
            TokKind::LBracket => bracket += 1,
            TokKind::RBracket => bracket -= 1,
            TokKind::LBrace => brace += 1,
            TokKind::RBrace => brace -= 1,
            TokKind::AmpAmp if paren == 0 && bracket == 0 && brace == 0 => {
                parts.push(&slice[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&slice[start..]);
    parts
}

fn matches_typeof_tag(ty: &Ty, tag: &str) -> bool {
    match tag {
        "string" => matches!(ty, Ty::String | Ty::StrLit(_)),
        "number" => matches!(ty, Ty::Number | Ty::Int),
        "boolean" => matches!(ty, Ty::Bool),
        "undefined" => matches!(ty, Ty::Undefined),
        "function" => matches!(ty, Ty::Func(_)),
        "object" => matches!(ty, Ty::Object(_) | Ty::Array(_) | Ty::Tuple(_) | Ty::Null),
        _ => false,
    }
}

fn narrow_typeof(tag: &str, existing: Option<&Ty>) -> Option<Ty> {
    match tag {
        "string" => Some(Ty::String),
        "number" => Some(Ty::Number),
        "boolean" => Some(Ty::Bool),
        "undefined" => Some(Ty::Undefined),
        "function" | "symbol" | "bigint" => Some(Ty::Any),
        "object" => match existing {
            Some(Ty::Object(_) | Ty::Array(_) | Ty::Tuple(_)) => existing.cloned(),
            Some(Ty::Union(arms)) => {
                let kept: Vec<Ty> = arms
                    .iter()
                    .filter(|t| matches_typeof_tag(t, "object"))
                    .cloned()
                    .collect();
                Some(if kept.is_empty() {
                    Ty::Any
                } else {
                    Ty::union(kept)
                })
            }
            _ => Some(Ty::Any),
        },
        _ => None,
    }
}

fn exclude_typeof(tag: &str, existing: Option<&Ty>) -> Option<Ty> {
    let Some(Ty::Union(arms)) = existing else {
        return None;
    };
    let kept: Vec<Ty> = arms
        .iter()
        .filter(|t| !matches_typeof_tag(t, tag))
        .cloned()
        .collect();
    if kept.is_empty() || kept.len() == arms.len() {
        None
    } else {
        Some(Ty::union(kept))
    }
}

fn narrow_is_array(existing: Option<&Ty>) -> Ty {
    match existing {
        Some(Ty::Array(_) | Ty::Tuple(_)) => existing.cloned().unwrap(),
        Some(Ty::Union(arms)) => {
            let kept: Vec<Ty> = arms
                .iter()
                .filter(|t| matches!(t, Ty::Array(_) | Ty::Tuple(_)))
                .cloned()
                .collect();
            if kept.is_empty() {
                Ty::Array(Box::new(Ty::Any))
            } else {
                Ty::union(kept)
            }
        }
        _ => Ty::Array(Box::new(Ty::Any)),
    }
}

fn exclude_array(existing: Option<&Ty>) -> Option<Ty> {
    let Some(Ty::Union(arms)) = existing else {
        return None;
    };
    let kept: Vec<Ty> = arms
        .iter()
        .filter(|t| !matches!(t, Ty::Array(_) | Ty::Tuple(_)))
        .cloned()
        .collect();
    if kept.is_empty() || kept.len() == arms.len() {
        None
    } else {
        Some(Ty::union(kept))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_dynamic_property_assignment_on_object_literal() {
        let tools = CellTools::encode(&[]).unwrap();
        let src = r#"
function build(opts) {
  const on = { source: opts.source, events: opts.events };
  if (opts.filter !== undefined && opts.filter !== null) {
    on.filter = opts.filter;
  }
  const f = on.filter;
  return { on, f };
}
"#;
        assert_eq!(typecheck_source(src, &tools), Ok(()));
    }

    #[test]
    fn still_catches_unassigned_property_read_on_object_literal() {
        let tools = CellTools::encode(&[]).unwrap();
        let src = r#"
const on = { source: "sauron", events: ["done"] };
on.filter = { app: "pyramid" };
const bad = on.nonexistent;
"#;
        let err = typecheck_source(src, &tools).unwrap_err();
        assert!(err.contains("nonexistent"), "unexpected error: {err}");
    }

    #[test]
    fn bracket_property_assignment_on_object_literal() {
        let tools = CellTools::encode(&[]).unwrap();
        let src = r#"
const bag = { a: 1 };
bag["b"] = "ok";
const b = bag.b;
"#;
        assert_eq!(typecheck_source(src, &tools), Ok(()));
    }

    #[test]
    fn for_loop_with_increment_and_if_body_does_not_misparse_block() {
        let code = r#"
const lines = ["a", "slate", "b"];
const hits = [];
for (let i = 0; i < lines.length; i++) {
  if (/slate/i.test(lines[i])) {
    hits.push(lines[i]);
  }
}
text(hits.join(","));
"#;
        let tools = CellTools::encode(&[]).unwrap();
        assert_eq!(typecheck_source(code, &tools), Ok(()));
    }

    #[test]
    fn empty_object_literal_allows_dynamic_dictionary_access() {
        let code = r#"
const data = {};
for (const k of ["spr", "icl"]) {
  data[k] = 1;
}
text(data.spr);
text(data["new|fact_card_program_daily|total"]);
"#;
        let tools = CellTools::encode(&[]).unwrap();
        assert_eq!(typecheck_source(code, &tools), Ok(()));
    }

    #[test]
    fn typeof_narrowing_in_ternary_if_and_and() {
        let code = r#"
const r = { answer: "ok", model: "x" };
const a = typeof r === "string" ? r.slice(0, 4000) : JSON.stringify(r).slice(0, 4000);
const b = typeof r !== "string" ? r.answer : r.slice(0, 10);
const c = "string" === typeof r ? r.toUpperCase() : r.model;
const d = typeof r === "string" && r.startsWith("a");
if (typeof r === "string") {
  text(r.slice(0, 5));
} else {
  text(r.answer);
}
const e = Array.isArray(r) ? r.map(x => x) : [r.answer];
text(a, b, c, d, e);
"#;
        let tools = CellTools::encode(&[]).unwrap();
        assert_eq!(typecheck_source(code, &tools), Ok(()));
    }
}
