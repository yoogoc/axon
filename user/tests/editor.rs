extern crate alloc;

#[path = "../src/editor.rs"]
mod editor;
use editor::Editor;

fn feed(editor: &mut Editor, bytes: &[u8], output: &mut String) -> Vec<String> {
    bytes
        .iter()
        .filter_map(|&byte| editor.input(byte, output).unwrap())
        .collect()
}

#[test]
fn echoes_ascii_and_submits_once_per_line_ending() {
    let mut editor = Editor::new();
    let mut output = String::new();
    assert_eq!(
        feed(&mut editor, b"a\0\xff b\r\nc\nd\r\r", &mut output),
        ["a b", "c", "d", ""]
    );
    assert_eq!(output, "a b\r\nc\r\nd\r\n\r\n");
}

#[test]
fn middle_edits_clear_the_tail_and_restore_the_cursor() {
    let mut editor = Editor::new();
    let mut output = String::new();
    assert!(feed(&mut editor, b"ac\x1b[Db", &mut output).is_empty());
    assert_eq!(output, "ac\x1b[D\rash> abc\x1b[K\x1b[1D");
    output.clear();
    assert_eq!(feed(&mut editor, b"\x7f\x1b[3~\n", &mut output), ["a"]);
    assert_eq!(output, "\rash> ac\x1b[K\x1b[1D\rash> a\x1b[K\r\n");
}

#[test]
fn cursor_stops_at_edges_and_unknown_sequences_do_not_leak() {
    let mut editor = Editor::new();
    let mut output = String::new();
    assert!(
        feed(
            &mut editor,
            b"\x08\x1b[D\x1b[C\x1b[3~\x1b[12;3~",
            &mut output
        )
        .is_empty()
    );
    assert!(output.is_empty());
    assert_eq!(
        feed(&mut editor, b"bc\x1b[Ha\x1b[CX\x1b[F\x08\r", &mut output),
        ["abX"]
    );
    assert_eq!(feed(&mut editor, b"b\x01a\x05c\r", &mut output), ["abc"]);
}

#[test]
fn full_line_rejects_more_input_but_remains_editable() {
    let mut editor = Editor::new();
    let mut output = String::new();
    feed(&mut editor, &[b'x'; 512], &mut output);
    output.clear();
    feed(&mut editor, b"y", &mut output);
    assert_eq!(output, "\x07");
    assert_eq!(
        feed(&mut editor, b"\x08z\r", &mut output),
        ["x".repeat(511) + "z"]
    );
}

#[test]
fn browsing_restores_the_draft_and_its_cursor() {
    let mut editor = Editor::new();
    let mut output = String::new();
    feed(&mut editor, b"first\rsecond\r ac\x1b[D", &mut output);
    output.clear();
    feed(
        &mut editor,
        b"\x1b[A\x1b[A\x1b[A\x1b[B\x1b[B\x1b[B",
        &mut output,
    );
    assert_eq!(
        output,
        concat!(
            "\rash> second\x1b[K\rash> first\x1b[K",
            "\rash> second\x1b[K\rash>  ac\x1b[K\x1b[1D"
        )
    );
    assert_eq!(feed(&mut editor, b"b\r", &mut output), [" abc"]);
}

#[test]
fn recalled_lines_are_copies_and_blank_or_repeated_commands_are_skipped() {
    let mut editor = Editor::new();
    let mut output = String::new();
    feed(&mut editor, b"one\rtwo\rtwo\r\r  \r", &mut output);
    assert_eq!(feed(&mut editor, b"\x1b[A\x1b[A!\r", &mut output), ["one!"]);
    assert_eq!(
        feed(&mut editor, b"\x1b[A\x1b[A\x1b[A\r", &mut output),
        ["one"]
    );
}

#[test]
fn history_evicts_the_oldest_entry() {
    let mut editor = Editor::new();
    let mut output = String::new();
    for n in 0..20 {
        feed(&mut editor, format!("{n}\r").as_bytes(), &mut output);
    }
    for _ in 0..20 {
        feed(&mut editor, b"\x1b[A", &mut output);
    }
    assert_eq!(feed(&mut editor, b"\r", &mut output), ["4"]);
}

#[test]
fn propagates_terminal_errors() {
    struct Broken;
    impl core::fmt::Write for Broken {
        fn write_str(&mut self, _: &str) -> core::fmt::Result {
            Err(core::fmt::Error)
        }
    }
    assert!(Editor::new().input(b'a', &mut Broken).is_err());
}
