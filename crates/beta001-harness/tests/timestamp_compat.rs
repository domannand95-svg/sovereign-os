//! Compatibility with the timestamp wire format used by signed service records.
use sovereign_agent_runtime::clock::Stamp;

#[test]
fn explicit_and_serde_keep_separate_grammars() {
    for (text, expected) in [
        ("2024-02-25T15:45:00-0400", "2024-02-25T19:45:00Z"),
        ("2024-02-25T15:45:00Z ", "2024-02-25T15:45:00Z"),
        ("+010000-01-01T00:00:00Z", "+10000-01-01T00:00:00Z"),
    ] {
        assert!(Stamp::parse_from_rfc3339(text).is_err());
        let value: Stamp = serde_json::from_value(serde_json::json!(text)).unwrap();
        assert_eq!(serde_json::to_value(value).unwrap(), expected);
    }
    for text in [
        "2024-02-25T15:45Z",
        "2024-02-25T15:45:00Z[UTC]",
        "2024-02-25T15:45:00-04",
        "2023-02-29T00:00:00Z",
    ] {
        assert!(Stamp::parse_from_rfc3339(text).is_err());
        assert!(serde_json::from_value::<Stamp>(serde_json::json!(text)).is_err());
    }
}

#[test]
fn typed_utc_and_signed_bytes_keep_precision() {
    for (input, suffix) in [
        ("", ""),
        (".12", ".120"),
        (".12345", ".123450"),
        (".123456780", ".123456780"),
        (".1234567899", ".123456789"),
    ] {
        let text = format!("2024-02-26T01:45:00{input}+10:00");
        let time = Stamp::parse_from_rfc3339(&text).unwrap();
        let utc = format!("2024-02-25T15:45:00{suffix}");
        assert_eq!(time.to_rfc3339(), format!("{utc}+00:00"));
        assert_eq!(serde_json::to_string(&time).unwrap(), format!("\"{utc}Z\""));
    }
}

#[test]
fn leap_second_is_distinct_until_midnight() {
    let parse = |s| Stamp::parse_from_rfc3339(s).unwrap();
    let before = parse("2016-12-31T23:59:59.500Z");
    let leap = parse("2016-12-31 23:59:60Z");
    let part = parse("2016-12-31T23:59:60.120Z");
    let end = parse("2017-01-01T00:00:00Z");
    assert!(before < leap && leap < part && part < end);
    assert_eq!(leap.checked_add_seconds(1), Some(end));
    assert_eq!(
        leap.checked_add_seconds(-1),
        Some(parse("2016-12-31T23:59:59Z"))
    );
    assert_eq!(end.whole_seconds_since(leap), 1);
    assert_eq!(leap.whole_seconds_since(end), -1);
    assert_eq!(part.to_rfc3339(), "2016-12-31T23:59:60.120+00:00");
    assert_eq!(
        serde_json::to_string(&part).unwrap(),
        "\"2016-12-31T23:59:60.120Z\""
    );
}

#[test]
fn skew_truncates_and_expiry_addition_is_checked() {
    let parse = |s| Stamp::parse_from_rfc3339(s).unwrap();
    let a = parse("2024-02-25T15:45:00.000000001Z");
    let b = parse("2024-02-25T15:50:01Z");
    assert_eq!(b.whole_seconds_since(a), 300);
    assert_eq!(a.whole_seconds_since(b), -300);
    assert!(a.checked_add_seconds(i64::MAX).is_none());
    assert!(a.checked_add_seconds(i64::MIN).is_none());
    assert_eq!(
        a.checked_add_seconds(900).unwrap().to_rfc3339(),
        "2024-02-25T16:00:00.000000001+00:00"
    );
}
