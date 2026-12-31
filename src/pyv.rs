//! What Python does with a value that json.loads returned: int(), float(), ==, `or`, str() and dict lookups,
//! with the exceptions that come out of it.

use crate::exc::{Exc, Kind, R, fail};
use crate::json::{self, Value};
use crate::py::{self, PyStr};

pub fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Int(_) => "int",
        Value::Float(_) => "float",
        Value::Str(_) => "str",
        Value::List(_) => "list",
        Value::Dict(_) => "dict",
    }
}

pub static NONE: Value = Value::Null;

/// value.get(key) where Python expects a dict.
pub fn get<'a>(v: &'a Value, key: &str) -> R<Option<&'a Value>> {
    match v {
        Value::Dict(_) => Ok(v.get(key)),
        other => fail(Kind::Attribute, format!("'{}' object has no attribute 'get'", type_name(other))),
    }
}

/// value.get(key), None when missing.
pub fn at<'a>(v: &'a Value, key: &str) -> R<&'a Value> {
    Ok(get(v, key)?.unwrap_or(&NONE))
}

/// value[key] with a str key.
pub fn index<'a>(v: &'a Value, key: &str) -> R<&'a Value> {
    match v {
        Value::Dict(_) => v.get(key).ok_or_else(|| Exc::new(Kind::Key, format!("'{key}'"))),
        other => fail(Kind::Type, format!("'{}' object is not subscriptable by a string", type_name(other))),
    }
}

/// int(value); saturates at the ends of i64 (every user clamps, rejects or compares).
pub fn int(v: &Value) -> R<i64> {
    match v {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Int(d) => Ok(d.parse().unwrap_or(if d.starts_with('-') { i64::MIN } else { i64::MAX })),
        Value::Float(f) if f.is_nan() => fail(Kind::Value, "cannot convert float NaN to integer"),
        Value::Float(f) if f.is_infinite() => fail(Kind::Overflow, "cannot convert float infinity to integer"),
        Value::Float(f) => Ok(f.trunc() as i64),
        Value::Str(s) => py::int(s).ok_or_else(|| Exc::new(Kind::Value, format!("invalid literal for int() with base 10: {}", repr_of(s)))),
        other => fail(Kind::Type, format!("int() argument must be a string, not '{}'", type_name(other))),
    }
}

fn repr_of(s: &[u32]) -> String {
    crate::url::text(&py::repr(&Value::Str(s.to_vec())))
}

/// float(value)
pub fn float(v: &Value) -> R<f64> {
    match v {
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::Int(d) => match d.parse::<f64>() {
            Ok(f) if f.is_finite() => Ok(f),
            _ => fail(Kind::Overflow, "int too large to convert to float"),
        },
        Value::Float(f) => Ok(*f),
        Value::Str(s) => py::float(s).ok_or_else(|| Exc::new(Kind::Value, format!("could not convert string to float: {}", repr_of(s)))),
        other => fail(Kind::Type, format!("float() argument must be a string or a real number, not '{}'", type_name(other))),
    }
}

/// A value used as a number in arithmetic (not parsed from text).
pub fn number(v: &Value) -> R<f64> {
    match v {
        Value::Bool(_) | Value::Int(_) | Value::Float(_) => float(v),
        other => fail(Kind::Type, format!("unsupported operand type: '{}'", type_name(other))),
    }
}

/// round(value) to an int, as a number.
pub fn round(v: &Value) -> R<f64> {
    let x = number(v).map_err(|_| Exc::new(Kind::Type, format!("type {} doesn't define __round__ method", type_name(v))))?;
    if x.is_nan() {
        return fail(Kind::Value, "cannot convert float NaN to integer");
    }
    if x.is_infinite() {
        return fail(Kind::Overflow, "cannot convert float infinity to integer");
    }
    Ok(py::round(x))
}

/// The int that round() gives, written out.
pub fn whole(x: f64) -> String {
    py::whole_text(x).unwrap_or_else(|| "0".into())
}

/// a == b
pub fn eq(a: &Value, b: &Value) -> bool {
    use Value::*;
    match (a, b) {
        (Null, Null) => true,
        (Str(x), Str(y)) => x == y,
        (List(x), List(y)) => x.len() == y.len() && x.iter().zip(y).all(|(a, b)| eq(a, b)),
        (Dict(x), Dict(y)) => {
            x.len() == y.len() && {
                let other: std::collections::HashMap<&PyStr, &Value> = y.iter().map(|(k, v)| (k, v)).collect();
                x.iter().all(|(k, v)| other.get(k).is_some_and(|w| eq(v, w)))
            }
        }
        (Int(x), Int(y)) => x == y || (x.as_ref() == "-0" && y.as_ref() == "0") || (x.as_ref() == "0" && y.as_ref() == "-0"),
        (Bool(_) | Int(_) | Float(_), Bool(_) | Int(_) | Float(_)) => matches!((float(a), float(b)), (Ok(x), Ok(y)) if x == y),
        _ => false,
    }
}

pub fn truthy(v: &Value) -> bool {
    py::truthy(v)
}

/// `a or b`
pub fn or<'a>(a: &'a Value, b: &'a Value) -> &'a Value {
    if truthy(a) { a } else { b }
}

/// str(value)
pub fn str_of(v: &Value) -> PyStr {
    py::str_of(v)
}

/// str(value) as UTF-8 (lone surrogates become U+FFFD).
pub fn text(v: &Value) -> String {
    crate::url::text(&py::str_of(v))
}

pub fn opt_float(x: Option<f64>) -> Value {
    x.map_or(Value::Null, Value::Float)
}

pub fn opt_text(x: Option<&str>) -> Value {
    x.map_or(Value::Null, Value::text)
}

/// json.loads with the message Python would give.
pub fn loads(bytes: &[u8]) -> R<Value> {
    json::loads(bytes).map_err(|e| match e {
        json::Error::Invalid(msg) => Exc::new(Kind::Value, msg),
        json::Error::TooDeep => Exc::new(Kind::Recursion, "maximum recursion depth exceeded while decoding a JSON object"),
    })
}
