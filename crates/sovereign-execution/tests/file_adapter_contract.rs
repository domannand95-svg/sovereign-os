use sovereign_execution::FileCreationOperation;

fn test_content() -> &'static [u8] {
    b"approved content"
}

fn test_operation() -> FileCreationOperation {
    FileCreationOperation {
        path: "archive/test.md".to_string(),
        content_hash: *blake3::hash(test_content()).as_bytes(),
    }
}

#[test]
fn content_hash_match_is_valid() {
    let operation = test_operation();

    assert!(operation.verify_content(test_content()));
}

#[test]
fn content_hash_mismatch_is_rejected() {
    let operation = test_operation();

    assert!(!operation.verify_content(b"modified content"));
}
