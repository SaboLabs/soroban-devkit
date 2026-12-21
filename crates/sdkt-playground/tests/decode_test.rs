//! Native tests for the XDR decoder glue in `sdkt-playground`.

use sdkt_playground::decode_xdr_parts;
use sdkt_xdr::DecodeError;

const SAMPLE_SCVAL_B64: &str = "AAAAAAAAAAIAAAAAAAAABHRlc3Q=";

#[test]
fn valid_scval_decodes_with_auto_and_explicit_hint() {
    let auto_json = decode_xdr_parts(SAMPLE_SCVAL_B64, None).expect("auto decode must succeed");
    assert!(auto_json.contains("\"bool\": false"), "got: {auto_json}");

    let typed_json =
        decode_xdr_parts(SAMPLE_SCVAL_B64, Some("scval")).expect("scval decode must succeed");
    assert_eq!(auto_json, typed_json);
}

#[test]
fn empty_payload_returns_empty_error() {
    let err = decode_xdr_parts("", None).expect_err("empty payload must fail");
    assert!(matches!(err, DecodeError::EmptyPayload));
}

#[test]
fn invalid_xdr_surfaces_decoder_error() {
    let err = decode_xdr_parts("!!!not-valid-base64-or-hex!!!", Some("scval"))
        .expect_err("invalid payload must fail");
    assert!(!err.to_string().is_empty());
}

#[test]
fn unknown_type_hint_is_rejected() {
    let err = decode_xdr_parts(SAMPLE_SCVAL_B64, Some("not_a_type"))
        .expect_err("unknown type hint must fail");
    assert!(matches!(err, DecodeError::TypeUnknown(_)));
    assert!(err.to_string().contains("not_a_type"));
}
