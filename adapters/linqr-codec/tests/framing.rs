#![forbid(unsafe_code)]
use linqr_codec::{WireFormat::*, WireFraming::*, wire::cbor::decode_cbor_value};
use linqr_wire::{WireResponse::*, WireSeekPage};
use serde_json::json;

#[test]
fn bare_rows_and_groups() {
    let values = [json!({"ticket":"line\nbreak"}), json!({"ticket":42})];
    for n in 0..=2 {
        let rows = &values[..n];
        for format in [Json, Ndjson, Sse, Cbor, CborSeq] {
            let mut bytes = vec![];
            format.write_rows(rows, &mut bytes).unwrap();
            for answer in [Rows(rows.to_vec()), Groups(rows.to_vec())] {
                let mut actual = vec![];
                format.write_with(&answer, BareRows, &mut actual).unwrap();
                assert_eq!(actual, bytes);
                let (mut tagged, mut original) = (vec![], vec![]);
                format
                    .write_with(&answer, TaggedAnswer, &mut tagged)
                    .unwrap();
                format.write(&answer, &mut original).unwrap();
                assert_eq!(original, tagged);
                assert_ne!(tagged, bytes);
            }
            match format {
                Json => assert_eq!(bytes, serde_json::to_vec(rows).unwrap()),
                Ndjson | Sse => assert_eq!(
                    bytes,
                    rows.iter()
                        .map(|r| if format == Sse {
                            format!("data: {r}\n\n")
                        } else {
                            format!("{r}\n")
                        })
                        .collect::<String>()
                        .as_bytes()
                ),
                Cbor => assert_eq!(
                    decode_cbor_value(&bytes).unwrap(),
                    (json!(rows), bytes.len())
                ),
                CborSeq => {
                    let mut rest = &bytes[..];
                    for expected in rows {
                        let (row, len) = decode_cbor_value(rest).unwrap();
                        assert_eq!(&row, expected);
                        rest = &rest[len..];
                    }
                    assert!(rest.is_empty());
                }
                _ => unreachable!(),
            }
        }
    }
    for f in [Protobuf, ProtoSchema, MultipartMixedReplace] {
        for rows in [&values[..], &[]] {
            assert_eq!(
                f.write_rows(rows, vec![]).unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }
}
#[test]
fn metadata_survives_bare_framing() {
    for answer in [
        Count(0),
        Exists(true),
        Page(WireSeekPage {
            items: vec![],
            next_cursor: Some("next".into()),
            has_more: true,
        }),
    ] {
        for format in [Json, Ndjson, Sse, Cbor, CborSeq] {
            let (mut a, mut b) = (vec![], vec![]);
            format.write(&answer, &mut a).unwrap();
            format.write_with(&answer, BareRows, &mut b).unwrap();
            assert_eq!(a, b);
        }
    }
}
