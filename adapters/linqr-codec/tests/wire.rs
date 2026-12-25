use linqr::prelude::*;
use linqr_codec::wire::cbor::{
    CborItem, decode_cbor_item, decode_cbor_value, encode_cbor_map_with_bytes,
    encode_cbor_seq_item, encode_cbor_value,
};
use linqr_codec::wire::protobuf::{
    decode_varint, encode_protobuf_delimited, encode_protobuf_row, encode_protobuf_rows,
    schema_to_proto3,
};
use linqr_codec::{Codec, WireFormat};
use serde_json::{Map, Value, json};

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
enum Health {
    Ok,
    Degraded,
    Down,
}

#[derive(Queryable)]
struct Telemetry {
    id: u64,
    delta: i64,
    ratio: f64,
    active: bool,
    label: String,
    health: Health,
    note: Option<String>,
    payload: Vec<u8>,
}

fn build_wire_codec() -> Codec {
    Codec::builder()
        .schema("telemetry", &["tel"], Telemetry::schema())
        .build()
        .unwrap()
}

// ============================================================================
// 1. WireFormat parsing & HTTP Accept header negotiation
// ============================================================================

#[test]
fn parses_wire_format_aliases_mimes_and_accept_headers() {
    let cases = [
        ("json", WireFormat::Json, "application/json", false, false),
        (
            "application/json; charset=utf-8",
            WireFormat::Json,
            "application/json",
            false,
            false,
        ),
        (
            "ndjson",
            WireFormat::Ndjson,
            "application/x-ndjson",
            false,
            true,
        ),
        (
            "jsonl",
            WireFormat::Ndjson,
            "application/x-ndjson",
            false,
            true,
        ),
        ("cbor", WireFormat::Cbor, "application/cbor", true, false),
        (
            "application/cbor",
            WireFormat::Cbor,
            "application/cbor",
            true,
            false,
        ),
        (
            "cbor-seq",
            WireFormat::CborSeq,
            "application/cbor-seq",
            true,
            true,
        ),
        (
            "cborseq",
            WireFormat::CborSeq,
            "application/cbor-seq",
            true,
            true,
        ),
        (
            "pb",
            WireFormat::Protobuf,
            "application/x-protobuf",
            true,
            false,
        ),
        (
            "application/protobuf",
            WireFormat::Protobuf,
            "application/x-protobuf",
            true,
            false,
        ),
        (
            "application/vnd.google.protobuf",
            WireFormat::Protobuf,
            "application/x-protobuf",
            true,
            false,
        ),
        (
            "proto3",
            WireFormat::ProtoSchema,
            "text/x-protobuf",
            false,
            false,
        ),
        (
            "text/x-protobuf",
            WireFormat::ProtoSchema,
            "text/x-protobuf",
            false,
            false,
        ),
        ("sse", WireFormat::Sse, "text/event-stream", false, true),
        (
            "multipart/x-mixed-replace; boundary=frame",
            WireFormat::MultipartMixedReplace,
            "multipart/x-mixed-replace",
            true,
            true,
        ),
        (
            "mjpeg",
            WireFormat::MultipartMixedReplace,
            "multipart/x-mixed-replace",
            true,
            true,
        ),
    ];

    for (raw, expected, mime, binary, streaming) in cases {
        let parsed = WireFormat::parse(raw).unwrap_or_else(|| panic!("failed to parse `{raw}`"));
        assert_eq!(parsed, expected);
        assert_eq!(parsed.as_mime(), mime);
        assert_eq!(parsed.is_binary(), binary);
        assert_eq!(parsed.is_streaming(), streaming);
    }

    assert_eq!(WireFormat::parse("unknown/type"), None);

    // HTTP Accept header negotiation.
    assert_eq!(WireFormat::from_accept_header("*/*"), None);
    assert_eq!(WireFormat::from_accept_header("text/html, */*;q=0.8"), None);
    assert_eq!(
        WireFormat::from_accept_header("application/json;q=0.5, application/cbor;q=0.9, */*;q=0.1"),
        Some(WireFormat::Cbor)
    );
    assert_eq!(
        WireFormat::from_accept_header("application/x-protobuf, application/json;q=0.9"),
        Some(WireFormat::Protobuf)
    );
    assert_eq!(
        WireFormat::from_accept_header("application/cbor;q=0, application/x-ndjson;q=0.7"),
        Some(WireFormat::Ndjson)
    );
    assert_eq!(
        WireFormat::from_accept_header("multipart/x-mixed-replace;boundary=frame"),
        Some(WireFormat::MultipartMixedReplace)
    );
}

// ============================================================================
// 2. RFC 8949 CBOR & RFC 8742 CBOR Sequences
// ============================================================================

#[test]
fn cbor_round_trips_all_json_primitives_boundaries_and_nested_structures() {
    let values = [
        Value::Null,
        json!(false),
        json!(true),
        json!(0_u64),
        json!(23_u64),
        json!(24_u64),
        json!(255_u64),
        json!(256_u64),
        json!(65_535_u64),
        json!(65_536_u64),
        json!(4_294_967_295_u64),
        json!(u64::MAX),
        json!(-1_i64),
        json!(-24_i64),
        json!(-25_i64),
        json!(-256_i64),
        json!(-65_537_i64),
        json!(i64::MIN),
        json!(0.5_f64),
        json!(-1234.5678_f64),
        json!(""),
        json!("hello 🌍 LinqR"),
        json!([1, -2, 3.25, true, false, null, "nested"]),
        json!({
            "a": 1,
            "b": { "c": [-100, 200, "x"] },
            "flag": true,
            "empty": null
        }),
    ];

    for val in &values {
        let encoded = encode_cbor_value(val);
        let (decoded, consumed) = decode_cbor_value(&encoded).unwrap_or_else(|e| {
            panic!("CBOR decode failed for {val}: {e}");
        });
        assert_eq!(consumed, encoded.len(), "for {val}");
        assert_eq!(&decoded, val, "round-trip mismatch for {val}");
    }

    // Spot-check exact RFC 8949 wire encodings.
    assert_eq!(encode_cbor_value(&Value::Null), vec![0xF6]);
    assert_eq!(encode_cbor_value(&json!(false)), vec![0xF4]);
    assert_eq!(encode_cbor_value(&json!(true)), vec![0xF5]);
    assert_eq!(encode_cbor_value(&json!(-1)), vec![0x20]);
    assert_eq!(encode_cbor_value(&json!(-100)), vec![0x38, 99]);
}

#[test]
fn cbor_map_with_bytes_encodes_raw_major_2_binary_blobs_and_cbor_seq_concatenates() {
    let mut meta = Map::new();
    meta.insert("seq".into(), json!(42));
    meta.insert("mime".into(), json!("image/png"));
    meta.insert("data".into(), json!("should-be-replaced-by-raw-bytes"));

    let png_magic: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    let encoded = encode_cbor_map_with_bytes(&meta, &[("data", png_magic)]);

    let (item, consumed) = decode_cbor_item(&encoded).unwrap();
    assert_eq!(consumed, encoded.len());

    let CborItem::Map(pairs) = item else {
        panic!("expected CBOR map");
    };
    assert_eq!(pairs.len(), 3);
    let data_entry = pairs
        .iter()
        .find(|(k, _)| *k == CborItem::Text("data".into()))
        .expect("data entry present");
    assert_eq!(data_entry.1, CborItem::Bytes(png_magic.to_vec()));

    // RFC 8742 CBOR Sequence multi-frame streaming round-trip.
    let frames = vec![
        json!({ "id": 1, "label": "alpha" }),
        json!({ "id": 2, "label": "beta" }),
        json!({ "id": 3, "label": "gamma" }),
    ];
    let mut seq_bytes = Vec::new();
    for frame in &frames {
        seq_bytes.extend_from_slice(&encode_cbor_seq_item(frame));
    }

    let mut decoded_frames = Vec::new();
    let mut offset = 0;
    while offset < seq_bytes.len() {
        let (val, used) = decode_cbor_value(&seq_bytes[offset..]).unwrap();
        decoded_frames.push(val);
        offset += used;
    }
    assert_eq!(decoded_frames, frames);
}

// ============================================================================
// 3. Standards-Compliant Protobuf v3 Wire Format & `.proto` Generation
// ============================================================================

/// Minimal wire-level protobuf field parser used to independently verify
/// every tag, wire type, varint, fixed64, and length-delimited payload.
#[derive(Debug, PartialEq)]
enum RawPbField {
    Varint(u32, u64),
    Fixed64(u32, [u8; 8]),
    Bytes(u32, Vec<u8>),
}

fn parse_raw_pb(bytes: &[u8]) -> Vec<RawPbField> {
    let mut fields = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let (tag, used) = decode_varint(&bytes[pos..]).unwrap();
        pos += used;
        let field_num = (tag >> 3) as u32;
        let wire_type = (tag & 0x07) as u8;
        match wire_type {
            0 => {
                let (v, u) = decode_varint(&bytes[pos..]).unwrap();
                pos += u;
                fields.push(RawPbField::Varint(field_num, v));
            }
            1 => {
                let mut fixed = [0u8; 8];
                fixed.copy_from_slice(&bytes[pos..pos + 8]);
                pos += 8;
                fields.push(RawPbField::Fixed64(field_num, fixed));
            }
            2 => {
                let (len, u) = decode_varint(&bytes[pos..]).unwrap();
                pos += u;
                let len = len as usize;
                fields.push(RawPbField::Bytes(field_num, bytes[pos..pos + len].to_vec()));
                pos += len;
            }
            other => panic!("unexpected protobuf wire type {other}"),
        }
    }
    fields
}

#[test]
fn protobuf_row_and_batch_encode_exact_proto3_wire_tags_and_values() {
    let schema = Telemetry::schema();
    let row1 = json!({
        "id": 42_u64,
        "delta": -7_i64,
        "ratio": 0.75_f64,
        "active": true,
        "label": "node-a",
        "health": "Degraded",
        "note": null,
        "payload": "0xdeadbeef"
    });
    let row2 = json!({
        "id": 99_u64,
        "delta": 12_i64,
        "ratio": -2.5_f64,
        "active": false,
        "label": "node-b",
        "health": "Ok",
        "note": "warm",
        "payload": [1, 2, 3]
    });

    // Verify single row wire fields: 1..=8 (note=null omitted!).
    let raw_row1 = encode_protobuf_row(schema, &row1).unwrap();
    let fields1 = parse_raw_pb(&raw_row1);
    assert_eq!(
        fields1,
        vec![
            RawPbField::Varint(1, 42),
            RawPbField::Varint(2, (-7_i64) as u64), // 10-byte two's-complement int64 varint!
            RawPbField::Fixed64(3, 0.75_f64.to_le_bytes()),
            RawPbField::Varint(4, 1),
            RawPbField::Bytes(5, b"node-a".to_vec()),
            RawPbField::Bytes(6, b"Degraded".to_vec()),
            // Field 7 (`note`) was null -> omitted!
            RawPbField::Bytes(8, vec![0xDE, 0xAD, 0xBE, 0xEF]),
        ]
    );

    // Verify batch wrapper: repeated Telemetry rows = 1 (tag 0x0A).
    let batch = encode_protobuf_rows(schema, &[row1.clone(), row2.clone()]).unwrap();
    let batch_fields = parse_raw_pb(&batch);
    assert_eq!(batch_fields.len(), 2);
    let RawPbField::Bytes(1, b1) = &batch_fields[0] else {
        panic!("expected field 1 bytes");
    };
    let RawPbField::Bytes(1, b2) = &batch_fields[1] else {
        panic!("expected field 1 bytes");
    };
    assert_eq!(b1, &raw_row1);

    let fields2 = parse_raw_pb(b2);
    assert_eq!(
        fields2,
        vec![
            RawPbField::Varint(1, 99),
            RawPbField::Varint(2, 12),
            RawPbField::Fixed64(3, (-2.5_f64).to_le_bytes()),
            RawPbField::Varint(4, 0),
            RawPbField::Bytes(5, b"node-b".to_vec()),
            RawPbField::Bytes(6, b"Ok".to_vec()),
            RawPbField::Bytes(7, b"warm".to_vec()),
            RawPbField::Bytes(8, vec![1, 2, 3]),
        ]
    );

    // Verify length-delimited streaming frame (`writeDelimitedTo`).
    let delimited = encode_protobuf_delimited(&raw_row1);
    let (len, prefix_bytes) = decode_varint(&delimited).unwrap();
    assert_eq!(len as usize, raw_row1.len());
    assert_eq!(&delimited[prefix_bytes..], raw_row1.as_slice());

    // Non-object row fails cleanly.
    assert!(encode_protobuf_row(schema, &json!(123)).is_err());
}

#[test]
fn schema_driven_rows_and_presented_answers() {
    let codec = build_wire_codec();
    let proto = codec
        .proto_schema("tel", Some("acme.telemetry.v1"))
        .unwrap();

    assert!(proto.starts_with("syntax = \"proto3\";\n\npackage acme.telemetry.v1;\n"));
    assert!(proto.contains("message Telemetry {\n"));
    assert!(proto.contains("  optional uint64 id = 1;\n"));
    assert!(proto.contains("  optional int64 delta = 2;\n"));
    assert!(proto.contains("  optional double ratio = 3;\n"));
    assert!(proto.contains("  optional bool active = 4;\n"));
    assert!(proto.contains("  optional string label = 5;\n"));
    assert!(proto.contains("  optional string health = 6; // enum: Ok | Degraded | Down\n"));
    assert!(proto.contains("  optional string note = 7; // nullable\n"));
    assert!(proto.contains("  optional bytes payload = 8;\n"));
    assert!(proto.contains("message TelemetryBatch {\n  repeated Telemetry rows = 1;\n}\n"));

    assert_eq!(
        codec.proto_schema("telemetry", None).unwrap(),
        schema_to_proto3(Telemetry::schema(), None)
    );

    let rows = vec![json!({
        "id": 1,
        "delta": -3,
        "ratio": 1.25,
        "active": true,
        "label": "a",
        "health": "Ok",
        "note": null,
        "payload": "cafe"
    })];

    let pb_bytes =
        linqr_codec::wire::protobuf::encode_protobuf_rows(Telemetry::schema(), &rows).unwrap();
    assert_eq!(parse_raw_pb(&pb_bytes).len(), 1);
    use linqr_wire::{WireResponse, WireSeekPage};
    for answer in [
        WireResponse::Page(WireSeekPage {
            items: rows.clone(),
            next_cursor: Some("next".into()),
            has_more: true,
        }),
        WireResponse::Rows(rows),
        WireResponse::Count(5),
        WireResponse::Exists(false),
    ] {
        let expected = serde_json::to_value(&answer).unwrap();
        for format in [
            WireFormat::Json,
            WireFormat::Ndjson,
            WireFormat::Sse,
            WireFormat::Cbor,
            WireFormat::CborSeq,
        ] {
            let mut bytes = Vec::new();
            format.write(&answer, &mut bytes).unwrap();
            match format {
                WireFormat::Cbor | WireFormat::CborSeq => assert_eq!(
                    decode_cbor_value(&bytes).unwrap(),
                    (expected.clone(), bytes.len())
                ),
                _ => {
                    let raw = match format {
                        WireFormat::Sse => bytes
                            .strip_prefix(b"data: ")
                            .unwrap()
                            .strip_suffix(b"\n\n")
                            .unwrap(),
                        WireFormat::Ndjson => bytes.strip_suffix(b"\n").unwrap(),
                        _ => bytes.as_slice(),
                    };
                    assert_eq!(serde_json::from_slice::<Value>(raw).unwrap(), expected);
                }
            }
        }
        for format in [
            WireFormat::Protobuf,
            WireFormat::ProtoSchema,
            WireFormat::MultipartMixedReplace,
        ] {
            let mut bytes = Vec::new();
            assert!(format.write(&answer, &mut bytes).is_err());
            assert!(bytes.is_empty());
        }
    }
}
