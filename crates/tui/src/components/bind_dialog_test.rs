use super::chunk_str;

#[test]
fn chunk_str_never_splits_multibyte_chars() {
    // 三字节字符按宽 2 切：每个 chunk 都是合法 UTF-8，无替换字符。
    let chunks = chunk_str("中文字符", 2);
    assert_eq!(chunks, vec!["中文".to_string(), "字符".to_string()]);
}

#[test]
fn chunk_str_ascii_respects_width_and_round_trips() {
    let url = "https://example.com/authorize?client_id=abc&state=xyz";
    let chunks = chunk_str(url, 20);
    assert!(chunks.iter().all(|c| c.chars().count() <= 20));
    assert_eq!(chunks.concat(), url);
}

#[test]
fn chunk_str_empty_and_zero_width_are_safe() {
    assert_eq!(chunk_str("", 10), vec![String::new()]);
    assert_eq!(chunk_str("abc", 0), vec!["a", "b", "c"]);
}
