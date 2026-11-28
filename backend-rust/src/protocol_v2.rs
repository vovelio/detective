//! JSON wire validation. Membership, domain rules and frame order are checked by the caller.

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Number, Value};
use std::fmt;
use thiserror::Error;

const SCHEMA: &str = include_str!("../../docs/schema/detective-protocol-v2.schema.json");
pub const MAX_WS_FRAME_BYTES: usize = 256 * 1024;
pub const MAX_PREVIEW_OR_CONTROL_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum WireError {
    #[error("protocol schema initialization failed")]
    InvalidSchema,
    #[error("frame exceeds the protocol byte limit")]
    FrameTooLarge,
    #[error("invalid JSON frame")]
    InvalidJson,
    #[error("frame does not match the protocol direction")]
    InvalidFrame,
}

/// Compile once on server startup and share across connections.
pub struct WireValidator {
    client: jsonschema::Validator,
    server: jsonschema::Validator,
    snapshot: jsonschema::Validator,
}

impl WireValidator {
    pub fn new() -> Result<Self, WireError> {
        let mut schema: Value =
            serde_json::from_str(SCHEMA).map_err(|_| WireError::InvalidSchema)?;
        Ok(Self {
            client: compile(&mut schema, "client_frame")?,
            server: compile(&mut schema, "server_frame")?,
            snapshot: compile(&mut schema, "snapshot")?,
        })
    }

    pub fn decode_client(&self, bytes: &[u8]) -> Result<Value, WireError> {
        check_ws_length(bytes.len())?;
        if bytes.len() > MAX_PREVIEW_OR_CONTROL_BYTES {
            // JSON objects have no required field order. Read the discriminator
            // without allocating a value tree for an oversized temporary frame.
            let header: FrameHeader =
                serde_json::from_slice(bytes).map_err(|_| WireError::InvalidJson)?;
            if header.kind != "command" {
                return Err(WireError::FrameTooLarge);
            }
        }
        decode(bytes, &self.client)
    }

    pub fn decode_server(&self, bytes: &[u8]) -> Result<Value, WireError> {
        check_ws_length(bytes.len())?;
        decode(bytes, &self.server)
    }

    /// Snapshot is an HTTP response. Its byte budget belongs to the HTTP adapter.
    pub fn decode_snapshot(&self, bytes: &[u8]) -> Result<Value, WireError> {
        decode(bytes, &self.snapshot)
    }

    pub fn encode_server(&self, frame: &Value) -> Result<Vec<u8>, WireError> {
        if !self.server.is_valid(frame) {
            return Err(WireError::InvalidFrame);
        }
        let bytes = serde_json::to_vec(frame).map_err(|_| WireError::InvalidFrame)?;
        check_ws_length(bytes.len())?;
        Ok(bytes)
    }
}

#[derive(Deserialize)]
struct FrameHeader {
    #[serde(rename = "type")]
    kind: String,
}

fn compile(schema: &mut Value, direction: &str) -> Result<jsonschema::Validator, WireError> {
    schema["$ref"] = Value::String(format!("#/$defs/{direction}"));
    jsonschema::options()
        .should_validate_formats(true)
        .build(schema)
        .map_err(|_| WireError::InvalidSchema)
}

fn check_ws_length(length: usize) -> Result<(), WireError> {
    if length > MAX_WS_FRAME_BYTES {
        Err(WireError::FrameTooLarge)
    } else {
        Ok(())
    }
}

fn decode(bytes: &[u8], validator: &jsonschema::Validator) -> Result<Value, WireError> {
    let frame = parse_unique_json(bytes).map_err(|_| WireError::InvalidJson)?;
    if validator.is_valid(&frame) {
        Ok(frame)
    } else {
        Err(WireError::InvalidFrame)
    }
}

pub(crate) fn parse_unique_json(bytes: &[u8]) -> Result<Value, serde_json::Error> {
    serde_json::from_slice(bytes).map(|UniqueJson(value)| value)
}

/// Reject repeated keys at any depth before schema validation. Deserializing
/// directly to Value would silently overwrite the earlier member of a pair.
struct UniqueJson(Value);

impl<'de> Deserialize<'de> for UniqueJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(UniqueJsonVisitor).map(Self)
    }
}

struct UniqueJsonVisitor;

impl<'de> Visitor<'de> for UniqueJsonVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value without repeated keys")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut input: M) -> Result<Value, M::Error> {
        let mut output = Map::new();
        while let Some(key) = input.next_key::<String>()? {
            if output.contains_key(&key) {
                return Err(de::Error::custom("repeated JSON key"));
            }
            output.insert(key, input.next_value::<UniqueJson>()?.0);
        }
        Ok(Value::Object(output))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut input: S) -> Result<Value, S::Error> {
        let mut output = Vec::new();
        while let Some(value) = input.next_element::<UniqueJson>()? {
            output.push(value.0);
        }
        Ok(Value::Array(output))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite number"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::LazyLock;

    static WIRE: LazyLock<WireValidator> = LazyLock::new(|| WireValidator::new().unwrap());
    const EXAMPLES: &str = include_str!("../../docs/examples/protocol-v2.json");

    #[test]
    fn validates_every_canonical_example_against_its_direction() {
        let fixtures: Value = serde_json::from_str(EXAMPLES).unwrap();
        for (direction, cases) in fixtures.as_object().unwrap() {
            for (name, frame) in cases.as_object().unwrap() {
                let bytes = serde_json::to_vec(frame).unwrap();
                let result = match direction.as_str() {
                    "client_frame" => WIRE.decode_client(&bytes),
                    "server_frame" => {
                        assert_eq!(WIRE.encode_server(frame).unwrap(), bytes);
                        WIRE.decode_server(&bytes)
                    }
                    "snapshot" => WIRE.decode_snapshot(&bytes),
                    _ => panic!("unknown fixture direction"),
                };
                assert!(result.is_ok(), "{direction}/{name}: {result:?}");
            }
        }
    }

    #[test]
    fn rejects_sender_injection_and_duplicate_decoded_keys() {
        let fixtures: Value = serde_json::from_str(EXAMPLES).unwrap();
        let frame = &fixtures["server_frame"]["preview"];
        assert_eq!(
            WIRE.decode_client(&serde_json::to_vec(frame).unwrap()),
            Err(WireError::InvalidFrame)
        );
        let mut client = fixtures["client_frame"]["stroke_append"].clone();
        client["data"]["payload"]["points"][0] = json!({"x": 1, "y": 2});
        let encoded = serde_json::to_string(&client).unwrap();
        let repeated = encoded.replace(r#""x":1"#, r#""x":0,"\u0078":1"#);
        assert_ne!(encoded, repeated);
        assert_eq!(
            WIRE.decode_client(repeated.as_bytes()),
            Err(WireError::InvalidJson)
        );
    }

    #[test]
    fn caps_frames_by_utf8_bytes_and_direction_before_value_materialization() {
        let large_unparseable = vec![0xff; MAX_WS_FRAME_BYTES + 1];
        assert_eq!(
            WIRE.decode_client(&large_unparseable),
            Err(WireError::FrameTooLarge)
        );
        assert_eq!(
            WIRE.decode_server(&large_unparseable),
            Err(WireError::FrameTooLarge)
        );
        let mut ping = br#"{"protocol_version":2,"type":"ping"}"#.to_vec();
        ping.resize(MAX_PREVIEW_OR_CONTROL_BYTES, b' ');
        assert!(WIRE.decode_client(&ping).is_ok());
        ping.push(b' ');
        assert_eq!(WIRE.decode_client(&ping), Err(WireError::FrameTooLarge));
        assert!(WIRE.decode_server(&ping).is_ok());
        let mut command = br#"{"data":{"action":"start","payload":{}},"expected_revision":0,"protocol_version":2,"operation_id":"426addc6-2c30-4fa0-8c7a-7d8be9c3d022","type":"command"}"#.to_vec();
        command.resize(MAX_WS_FRAME_BYTES, b' ');
        assert!(WIRE.decode_client(&command).is_ok());
    }

    #[test]
    fn rejects_malformed_json_without_exposing_contents() {
        for frame in [
            &b"\xff"[..],
            br#"{"type":"\ud800"}"#,
            br#"{"type":"ping","value":1e999}"#,
            br#"{"type":"ping","protocol_version":2} null"#,
        ] {
            assert_eq!(WIRE.decode_client(frame), Err(WireError::InvalidJson));
        }
    }
}
