use super::*;

#[test]
fn counts_keys_at_any_depth() {
    let mut scanner = JsonKeyScanner::new();
    let json = r#"{"a":1,"b":{"c":2,"d":[{"e":3}]}}"#;
    assert!(!scanner.process(json.as_bytes(), 100));
    assert_eq!(scanner.key_count(), 5);
}

#[test]
fn keys_inside_string_values_do_not_count() {
    let mut scanner = JsonKeyScanner::new();
    // A string value embedding 300 JSON-looking key:value pairs must not
    // trip the cap.
    let json = r#"{"path":"x.json","content":"\"k\":false,\"k2\":true,"}"#;
    assert!(!scanner.process(json.as_bytes(), 100));
    assert_eq!(scanner.key_count(), 2);
}

#[test]
fn cap_trips_once_count_exceeds() {
    use std::fmt::Write as _;
    let mut scanner = JsonKeyScanner::new();
    let mut json = String::from("{");
    for i in 0..100 {
        let _ = write!(json, "\"k{i}\":{i},");
    }
    json.push_str("\"last\":true}");
    // 101 keys: cap of 100 trips.
    assert!(scanner.process(json.as_bytes(), 100));
    assert_eq!(scanner.key_count(), 101);
}

#[test]
fn exactly_at_cap_does_not_trip() {
    use std::fmt::Write as _;
    let mut scanner = JsonKeyScanner::new();
    let mut json = String::from("{");
    for i in 0..99 {
        let _ = write!(json, "\"k{i}\":{i},");
    }
    json.push_str("\"last\":true}");
    assert!(!scanner.process(json.as_bytes(), 100));
    assert_eq!(scanner.key_count(), 100);
}

#[test]
fn degenerate_repeated_keys_trip_cap() {
    use std::fmt::Write as _;
    let mut scanner = JsonKeyScanner::new();
    let mut json = String::from("{\"path\":\"x\",");
    for i in 0..120 {
        let _ = write!(json, "\"replace_all{i}\":false,");
    }
    assert!(scanner.process(json.as_bytes(), 100));
}

#[test]
fn degenerate_keys_at_nested_depth_trip_cap() {
    use std::fmt::Write as _;
    let mut scanner = JsonKeyScanner::new();
    let mut json = String::from("{\"a\":{\"");
    for i in 0..120 {
        let _ = write!(json, "k{i}\":false,\"");
    }
    assert!(scanner.process(json.as_bytes(), 100));
}

#[test]
fn works_incrementally_across_chunks() {
    let mut scanner = JsonKeyScanner::new();
    // Key string opens in one chunk, closes in the next, colon in a third.
    assert!(!scanner.process(b"{\"lon", 100));
    assert!(!scanner.process(b"g_key_name", 100));
    assert!(!scanner.process(b"\":true}", 100));
    assert_eq!(scanner.key_count(), 1);
}

#[test]
fn escaped_quote_inside_key_does_not_close_string() {
    let mut scanner = JsonKeyScanner::new();
    // The \" inside the key must not terminate it; one key total.
    let json = r#"{"a\"b":1}"#;
    assert!(!scanner.process(json.as_bytes(), 100));
    assert_eq!(scanner.key_count(), 1);
}

#[test]
fn escape_at_chunk_boundary_carries_over() {
    let mut scanner = JsonKeyScanner::new();
    assert!(!scanner.process(b"{\"a\\", 100));
    assert!(!scanner.process(b"\"b\":1}", 100));
    assert_eq!(scanner.key_count(), 1);
}

#[test]
fn colon_inside_key_string_does_not_count() {
    let mut scanner = JsonKeyScanner::new();
    let json = r#"{"a:b":1}"#;
    assert!(!scanner.process(json.as_bytes(), 100));
    assert_eq!(scanner.key_count(), 1);
}

#[test]
fn multibyte_whitespace_between_key_and_colon_does_not_break_counting() {
    let mut scanner = JsonKeyScanner::new();
    // Full-width space (U+3000, 3 bytes) between the key and the colon.
    let json = "{\"a\"\u{3000}:1}";
    assert!(!scanner.process(json.as_bytes(), 100));
    assert_eq!(scanner.key_count(), 1);
}

#[test]
fn array_of_strings_with_colons_counts_no_keys() {
    let mut scanner = JsonKeyScanner::new();
    let json = r#"{"list":["a:b","c:d"]}"#;
    assert!(!scanner.process(json.as_bytes(), 100));
    assert_eq!(scanner.key_count(), 1);
}
