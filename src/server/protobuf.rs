//! Converts bodies in Protobuf to JSON. kubectl uses this format for objects that it builds itself,
//! and many other clients use it for everything.

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::api::document::precise_timestamp;
use crate::api::schema::{self, Container, Presence};
use crate::api::{ApiError, Resource};

pub(super) const MEDIA_TYPE: &str = "application/vnd.kubernetes.protobuf";
/// Every body starts with these bytes.
const MAGIC: &[u8] = b"k8s\0";
/// How deep messages can contain each other.
const MAX_DEPTH: usize = 64;

/// The value of a field on the wire.
#[derive(Clone, Copy)]
enum Wire<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

impl<'a> Wire<'a> {
    fn number(self) -> Result<i64, String> {
        match self {
            Self::Number(number) => Ok(number.cast_signed()),
            Self::Bytes(_) => Err("a number is missing".to_owned()),
        }
    }

    fn bytes(self) -> Result<&'a [u8], String> {
        match self {
            Self::Bytes(bytes) => Ok(bytes),
            Self::Number(_) => Err("a text or message is missing".to_owned()),
        }
    }

    fn text(self) -> Result<&'a str, String> {
        std::str::from_utf8(self.bytes()?).map_err(|error| error.to_string())
    }
}

/// Reads the fields of a message.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    /// Get the number and the value of the next field.
    fn next(&mut self) -> Result<Option<(u64, Wire<'a>)>, String> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let key = self.varint()?;
        let value = match key & 7 {
            0 => Wire::Number(self.varint()?),
            1 => Wire::Bytes(self.take(8)?),
            2 => {
                let length = self.varint()?;
                Wire::Bytes(self.take(usize::try_from(length).unwrap_or(usize::MAX))?)
            }
            5 => Wire::Bytes(self.take(4)?),
            other => return Err(format!("the wire type {other} is unknown")),
        };
        Ok(Some((key >> 3, value)))
    }

    fn varint(&mut self) -> Result<u64, String> {
        let mut result = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.take(1)?[0];
            result |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
        }
        Err("a number is too long".to_owned())
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], String> {
        let (taken, rest) = self.0.split_at_checked(length).ok_or("it ends too early")?;
        self.0 = rest;
        Ok(taken)
    }
}

/// Get one field of a small message.
fn get(message: &[u8], number: u64) -> Result<Option<Wire<'_>>, String> {
    let mut reader = Reader(message);
    let mut found = None;
    while let Some((other, value)) = reader.next()? {
        if other == number {
            found = Some(value);
        }
    }
    Ok(found)
}

fn get_text(message: &[u8], number: u64) -> Result<&str, String> {
    get(message, number)?.map_or(Ok(""), Wire::text)
}

/// Convert a body to the JSON form of the object.
pub(super) fn decode(body: &[u8]) -> Result<Value, ApiError> {
    convert(body).map_err(|error| {
        ApiError::bad_request(format!("the body is not a valid Protobuf object: {error}"))
    })
}

fn convert(body: &[u8]) -> Result<Value, String> {
    let envelope = body.strip_prefix(MAGIC).ok_or("the prefix is missing")?;
    let meta = get(envelope, 1)?.map_or(Ok(&[][..]), Wire::bytes)?;
    let (api_version, kind) = (get_text(meta, 1)?, get_text(meta, 2)?);
    let raw = get(envelope, 2)?.map_or(Ok(&[][..]), Wire::bytes)?;
    let mut fields = Map::new();
    read(&message_name(api_version, kind)?, raw, &mut fields, 0)?;
    fields.insert("apiVersion".to_owned(), api_version.into());
    fields.insert("kind".to_owned(), kind.into());
    Ok(fields.into())
}

/// Find the message for a type.
fn message_name(api_version: &str, kind: &str) -> Result<String, String> {
    // The options have the version of the objects that they are about.
    if kind == "DeleteOptions" {
        return Ok("meta.DeleteOptions".to_owned());
    }
    let (group, version) = api_version.split_once('/').unwrap_or(("", api_version));
    let is_known = version == Resource::version_of(group)
        || Resource::in_group(group)
            .any(|resource| resource.version() == version && resource.kind == kind);
    let name = match (api_version, kind) {
        // The only type of the older version that is still in use.
        ("autoscaling/v1", "Scale") => "autoscaling.Scale".to_owned(),
        _ => schema::message_name(group, version, kind),
    };
    if !(is_known || name == "autoscaling.Scale") || schema::fields(&name).is_none() {
        return Err(format!("the type {kind:?} in {api_version:?} is unknown"));
    }
    Ok(name)
}

/// Add the fields of a message to an object. Unknown ones are skipped.
fn read(
    message: &str,
    bytes: &[u8],
    object: &mut Map<String, Value>,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("it is nested too deeply".to_owned());
    }
    let fields =
        schema::fields(message).ok_or_else(|| format!("the message {message:?} is unknown"))?;
    let mut reader = Reader(bytes);
    while let Some((number, wire)) = reader.next()? {
        let Some(field) = fields.iter().find(|field| field.number == number) else {
            continue;
        };
        if field.presence == Presence::Inline {
            read(field.kind, wire.bytes()?, object, depth + 1)?;
            continue;
        }
        let at = |error: String| format!("{message}.{}: {error}", field.name);
        match field.container {
            Container::One => {
                let value = value(field.kind, wire, depth).map_err(at)?;
                let can_omit = field.presence == Presence::OmitEmpty;
                // JSON has a null for a time that is not set, unless the field can be omitted.
                let is_time = ["time", "microtime"].contains(&field.kind);
                let is_empty = value.is_null() && (can_omit || !is_time)
                    || can_omit && (value == "" || value == 0 || value == false);
                if !is_empty {
                    object.insert(field.name.to_owned(), value);
                }
            }
            Container::List => {
                let list = object.entry(field.name).or_insert_with(|| json!([]));
                let list = list.as_array_mut().ok_or("a list is missing")?;
                match wire {
                    // Several numbers can be packed together.
                    Wire::Bytes(bytes) if field.kind == "int" => {
                        let mut numbers = Reader(bytes);
                        while !numbers.0.is_empty() {
                            list.push(numbers.varint().map_err(at)?.cast_signed().into());
                        }
                    }
                    _ => list.push(value(field.kind, wire, depth).map_err(at)?),
                }
            }
            Container::Map | Container::MapOfLists => {
                let entry = wire.bytes().map_err(at)?;
                let key = get_text(entry, 1).map_err(at)?.to_owned();
                let content = get(entry, 2).map_err(at)?.unwrap_or(Wire::Bytes(&[]));
                let content = if field.container == Container::Map {
                    value(field.kind, content, depth).map_err(at)?
                } else {
                    let mut items = Reader(content.bytes().map_err(at)?);
                    let mut list = Vec::new();
                    while let Some((_, item)) = items.next().map_err(at)? {
                        list.push(value(field.kind, item, depth).map_err(at)?);
                    }
                    list.into()
                };
                let map = object.entry(field.name).or_insert_with(|| json!({}));
                let map = map.as_object_mut().ok_or("a map is missing")?;
                map.insert(key, content);
            }
        }
    }
    Ok(())
}

/// Convert a single value. Null stands for a time that is not set.
fn value(kind: &str, wire: Wire, depth: usize) -> Result<Value, String> {
    Ok(match kind {
        "string" => wire.text()?.into(),
        "int" => wire.number()?.into(),
        "bool" => (wire.number()? != 0).into(),
        "bytes" => BASE64_STANDARD.encode(wire.bytes()?).into(),
        "quantity" => match get_text(wire.bytes()?, 1)? {
            "" => "0".into(),
            quantity => quantity.into(),
        },
        "intorstring" => {
            let message = wire.bytes()?;
            let number = |field| get(message, field)?.map_or(Ok(0), Wire::number);
            if number(1)? == 0 {
                // Only 32 bits are used.
                number(2)?.into()
            } else {
                get_text(message, 3)?.into()
            }
        }
        "raw" => {
            let raw = get(wire.bytes()?, 1)?.map_or(Ok(&[][..]), Wire::bytes)?;
            if raw.is_empty() {
                return Ok(Value::Null);
            }
            serde_json::from_slice(raw).map_err(|error| error.to_string())?
        }
        "float" => {
            let bytes = wire.bytes()?.try_into();
            let number = f64::from_le_bytes(bytes.map_err(|_| "a number is missing")?);
            // Whole numbers have no fraction in JSON.
            #[allow(clippy::cast_possible_truncation)]
            if number.fract() == 0.0 && number.abs() < 1e15 {
                (number as i64).into()
            } else {
                number.into()
            }
        }
        // A schema, or something simpler.
        "schemaorbool" | "schemaorarray" | "schemaorstrings" => {
            let message = wire.bytes()?;
            let schema = "apiextensions.JSONSchemaProps";
            let schema = |wire| value(schema, wire, depth + 1);
            let first = if kind == "schemaorbool" { 2 } else { 1 };
            if let Some(wire) = get(message, first)? {
                return schema(wire);
            }
            if kind == "schemaorbool" {
                return Ok((get(message, 1)?.map_or(Ok(0), Wire::number)? != 0).into());
            }
            let mut list = Vec::new();
            let mut reader = Reader(message);
            while let Some((_, wire)) = reader.next()? {
                list.push(if kind == "schemaorarray" {
                    schema(wire)?
                } else {
                    wire.text()?.into()
                });
            }
            list.into()
        }
        "duration" => {
            let nanoseconds = get(wire.bytes()?, 1)?.map_or(Ok(0), Wire::number)?;
            format!("{nanoseconds}ns").into()
        }
        "time" | "microtime" => {
            let message = wire.bytes()?;
            if message.is_empty() {
                return Ok(Value::Null);
            }
            let number = |field| get(message, field)?.map_or(Ok(0), Wire::number);
            let time = OffsetDateTime::from_unix_timestamp(number(1)?);
            let time = time.map_err(|error| error.to_string())?;
            if kind == "time" {
                time.format(&Rfc3339)
                    .map_err(|error| error.to_string())?
                    .into()
            } else {
                let nanoseconds = u32::try_from(number(2)?).map_err(|error| error.to_string())?;
                let time = time.replace_nanosecond(nanoseconds);
                precise_timestamp(time.map_err(|error| error.to_string())?).into()
            }
        }
        message => {
            let mut object = Map::new();
            read(message, wire.bytes()?, &mut object, depth + 1)?;
            object.into()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz::repeat;

    fn number(field: u8, value: u8) -> Vec<u8> {
        vec![field << 3, value]
    }

    fn bytes(field: u8, content: impl AsRef<[u8]>) -> Vec<u8> {
        let content = content.as_ref();
        let length = u8::try_from(content.len()).expect("short");
        assert!(length < 128);
        [&[field << 3 | 2, length], content].concat()
    }

    fn body(api_version: &str, kind: &str, raw: &[u8]) -> Vec<u8> {
        let meta = [bytes(1, api_version), bytes(2, kind)].concat();
        [MAGIC, &bytes(1, meta), &bytes(2, raw)].concat()
    }

    #[test]
    fn services_become_json() {
        let port = [
            bytes(1, ""),
            number(3, 80),
            bytes(4, [number(1, 1), number(2, 0), bytes(3, "http")].concat()),
            number(5, 0),
        ];
        let selector = [bytes(1, "app"), bytes(2, "web")].concat();
        let spec = [
            bytes(1, port.concat()),
            bytes(2, selector),
            // `false` has a meaning here, but not in `publishNotReadyAddresses`.
            vec![0xa0, 0x01, 0],
            number(13, 0),
            bytes(3, ""),
        ];
        let metadata = [bytes(1, "web"), bytes(8, "")].concat();
        let raw = [bytes(1, metadata), bytes(2, spec.concat()), number(15, 1)];
        let service = decode(&body("v1", "Service", &raw.concat())).expect("service");
        assert_eq!(
            service,
            json!({
                "apiVersion": "v1",
                "kind": "Service",
                "metadata": {"name": "web"},
                "spec": {
                    "ports": [{"port": 80, "targetPort": "http"}],
                    "selector": {"app": "web"},
                    "allocateLoadBalancerNodePorts": false,
                },
            })
        );
    }

    #[test]
    fn schemas_become_json() {
        let text = [bytes(5, "string")].concat();
        let limits = [&[9 << 3 | 1][..], &2.5_f64.to_le_bytes()].concat();
        let map = [bytes(5, "object"), vec![0xf2, 0x01, 2, 8, 1]].concat();
        let entry = |name, schema: Vec<u8>| {
            let entry = [bytes(1, name), bytes(2, schema)].concat();
            [
                vec![0xea, 0x01, u8::try_from(entry.len()).expect("short")],
                entry,
            ]
            .concat()
        };
        let schema = [entry("a", text), entry("b", limits), entry("c", map)].concat();
        let mut object = Map::new();
        read("apiextensions.JSONSchemaProps", &schema, &mut object, 0).expect("read");
        assert_eq!(
            Value::from(object),
            json!({"properties": {
                "a": {"type": "string"},
                "b": {"maximum": 2.5},
                "c": {"type": "object", "additionalProperties": true},
            }})
        );
    }

    #[test]
    fn special_types_have_their_own_form() {
        let source = bytes(6, [bytes(1, "settings")].concat());
        let volume = [bytes(1, "a"), bytes(2, source)].concat();
        let data = [bytes(1, "key"), bytes(2, [0, 255])].concat();
        let secret = decode(&body("v1", "Secret", &bytes(2, data))).expect("secret");
        assert_eq!(secret["data"], json!({"key": "AP8="}));
        let pod = decode(&body("v1", "Pod", &bytes(2, bytes(1, volume)))).expect("pod");
        let volume = json!({"name": "a", "secret": {"secretName": "settings"}});
        assert_eq!(pod["spec"]["volumes"], json!([volume]));

        let time = [number(1, 60), number(2, 5)].concat();
        let lease = bytes(2, [bytes(3, &time), number(2, 15)].concat());
        let lease = decode(&body("coordination.k8s.io/v1", "Lease", &lease)).expect("lease");
        assert_eq!(
            lease["spec"],
            json!({
                "acquireTime": "1970-01-01T00:01:00.000000Z",
                "leaseDurationSeconds": 15,
            })
        );

        let condition = [bytes(1, "Ready"), bytes(4, "")].concat();
        let status = bytes(3, bytes(2, condition));
        let service = decode(&body("v1", "Service", &status)).expect("service");
        let condition = &service["status"]["conditions"][0];
        assert_eq!(condition["type"], "Ready");
        assert!(
            condition
                .as_object()
                .expect("object")
                .contains_key("lastTransitionTime")
        );
    }

    #[test]
    fn damaged_bodies_are_refused() {
        let hpa = body(
            "autoscaling/v2",
            "HorizontalPodAutoscaler",
            &bytes(2, number(3, 5)),
        );
        assert_eq!(decode(&hpa).expect("autoscaler")["spec"]["maxReplicas"], 5);
        let scale = body("autoscaling/v1", "Scale", &bytes(2, number(1, 5)));
        assert_eq!(decode(&scale).expect("scale")["spec"]["replicas"], 5);
        assert!(decode(&body("autoscaling/v2beta2", "HorizontalPodAutoscaler", &[])).is_err());

        let good = body("v1", "Pod", &bytes(1, bytes(1, "web")));
        assert!(decode(&good).is_ok());
        assert!(decode(&good[1..]).is_err());
        assert!(decode(&good[..good.len() - 1]).is_err());
        assert!(decode(b"k8s\0\xff").is_err());
        assert!(decode(&body("v1", "Other", &[])).is_err());
        assert!(decode(&body("apps/v2", "Deployment", &[])).is_err());
        assert!(decode(&body("v1", "Pod", &number(1, 1))).is_err());
        assert!(decode(&body("v1", "Pod", &bytes(1, bytes(1, [0xff])))).is_err());
    }

    #[test]
    fn random_bodies_never_panic() {
        let port = [bytes(1, "http"), number(3, 80), bytes(4, bytes(3, "web"))].concat();
        let spec = [
            bytes(1, port),
            bytes(2, [bytes(1, "app"), bytes(2, "a")].concat()),
        ]
        .concat();
        let service = [bytes(1, bytes(1, "web")), bytes(2, spec)].concat();
        let good = body("v1", "Service", &service);
        assert!(decode(&good).is_ok());
        repeat(20_000, |random| {
            let mut damaged = good.clone();
            random.damage_bytes(&mut damaged);
            let _ = decode(&damaged);
        });
    }
}
