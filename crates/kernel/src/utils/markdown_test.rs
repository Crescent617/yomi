use super::{map_outside_fences, FenceTracker};

fn upper(segment: &str, out: &mut String) {
    out.push_str(&segment.to_uppercase());
}

#[test]
fn plain_text_maps_whole() {
    assert_eq!(map_outside_fences("hello", &upper), "HELLO");
}

#[test]
fn fenced_run_passes_verbatim() {
    let text = "before\n```\nkeep me\n```\nafter";
    assert_eq!(
        map_outside_fences(text, &upper),
        "BEFORE\n```\nkeep me\n```\nAFTER"
    );
}

#[test]
fn indented_marker_counts_as_fence() {
    let text = "a\n  ```rust\nkeep\n  ```\nb";
    assert_eq!(
        map_outside_fences(text, &upper),
        "A\n  ```rust\nkeep\n  ```\nB"
    );
}

#[test]
fn inline_backticks_are_not_fences() {
    assert_eq!(map_outside_fences("a `x` b", &upper), "A `X` B");
}

#[test]
fn unterminated_fence_swallows_rest_verbatim() {
    let text = "a\n```\nkeep\nkeep2";
    assert_eq!(map_outside_fences(text, &upper), "A\n```\nkeep\nkeep2");
}

#[test]
fn multiple_fences_split_runs() {
    let text = "```\nx\n```\nmid\n```\ny\n```\nend";
    assert_eq!(
        map_outside_fences(text, &upper),
        "```\nx\n```\nMID\n```\ny\n```\nEND"
    );
}

#[test]
fn empty_text_maps_to_empty() {
    assert_eq!(map_outside_fences("", &upper), "");
}

#[test]
fn fence_tracker_follows_commonmark_closers() {
    // Same-char run at least as long closes; info-string lines are openers.
    let mut fence = FenceTracker::new();
    for line in ["```rust", "code", "```"] {
        fence.feed(line);
    }
    assert!(!fence.is_open(), "closer must close the block");

    // A shorter run does not close; a bare longer one does.
    let mut fence = FenceTracker::new();
    for line in ["````", "```", "code", "`````"] {
        fence.feed(line);
    }
    assert!(!fence.is_open());

    // Wrong marker char never closes a backtick fence.
    let mut fence = FenceTracker::new();
    for line in ["```", "~~~", "```"] {
        fence.feed(line);
    }
    assert!(
        !fence.is_open(),
        "the bare ``` after the ~~~ content closes the original fence"
    );

    // Indented 4+ spaces is an indented code block, not a fence.
    let mut fence = FenceTracker::new();
    fence.feed("    ```");
    assert!(!fence.is_open());

    // An opener is reported back so the caller can append its closer.
    let mut fence = FenceTracker::new();
    fence.feed("````");
    fence.feed("rust");
    assert_eq!(fence.open_fence(), Some(('`', 4)));

    // CRLF lines close like LF ones.
    let mut fence = FenceTracker::new();
    fence.feed("```\r");
    assert!(fence.is_open());
    fence.feed("```\r");
    assert!(!fence.is_open());
}
