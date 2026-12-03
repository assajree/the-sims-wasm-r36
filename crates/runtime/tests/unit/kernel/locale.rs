use super::*;
#[test]
fn ascii_classes_cover_the_crt_contract() {
    assert_eq!(classify(b'A'.into()).unwrap() & 0x1ff, UPPER | ALPHA | HEX);
    assert_eq!(classify(b'z'.into()).unwrap() & 0x1ff, LOWER | ALPHA);
    assert_eq!(classify(b'9'.into()).unwrap() & 0x1ff, DIGIT | HEX);
    assert_eq!(classify(b' '.into()).unwrap() & 0x1ff, SPACE | BLANK);
    assert_eq!(
        classify(b'\t'.into()).unwrap() & 0x1ff,
        SPACE | BLANK | CONTROL
    );
    assert_eq!(classify(b'\n'.into()).unwrap() & 0x1ff, SPACE | CONTROL);
    assert_eq!(classify(b'_'.into()).unwrap() & 0x1ff, PUNCT);
    assert_eq!(classify(0).unwrap() & 0x1ff, CONTROL);
    assert_eq!(classify(0xe9).unwrap() & (ALPHA | LOWER), ALPHA | LOWER);
    assert_eq!(classify(0x0e01).unwrap() & (DEFINED | ALPHA), DEFINED | ALPHA); // ก
    assert_eq!(classify(0x0e50).unwrap() & (DEFINED | DIGIT), DEFINED | DIGIT); // ๐
    assert_eq!(classify(0x0e3f).unwrap() & (DEFINED | PUNCT), DEFINED | PUNCT); // ฿
    assert!(classify(0xd800).is_err());
}

#[test]
fn cp874_roundtrips_thai_text() {
    // "สวัสดี" in Windows-874: ส=0xCA, ว=0xC7, ั=0xD1, ส=0xCA, ด=0xB4, ี=0xD5
    let bytes = [0xca, 0xc7, 0xd1, 0xca, 0xb4, 0xd5];
    let decoded = text::decode_bytes_to_string(&bytes, 874);
    assert_eq!(decoded, "สวัสดี");
    for (&b, ch) in bytes.iter().zip(decoded.chars()) {
        assert_eq!(text::encode_unit_cp(ch as u16, 874), Some(b));
    }
}
