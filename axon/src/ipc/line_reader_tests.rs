use tokio::io::BufReader;

use super::{ReadLineOutcome, read_bounded_line};
use crate::ipc::MAX_IPC_LINE_LENGTH;

#[tokio::test]
async fn exact_limit_line_succeeds_and_one_byte_more_fails() {
    let exact_body = vec![b'a'; MAX_IPC_LINE_LENGTH - 1];
    let mut exact_frame = exact_body.clone();
    exact_frame.push(b'\n');

    let mut reader = BufReader::new(exact_frame.as_slice());
    let mut buf = Vec::new();
    let outcome = read_bounded_line(&mut reader, &mut buf, MAX_IPC_LINE_LENGTH)
        .await
        .expect("read exact");
    assert_eq!(outcome, ReadLineOutcome::Line);
    assert_eq!(buf, exact_body);
    assert_eq!(
        read_bounded_line(&mut reader, &mut buf, MAX_IPC_LINE_LENGTH)
            .await
            .expect("eof"),
        ReadLineOutcome::Eof
    );

    let mut overlong = vec![b'a'; MAX_IPC_LINE_LENGTH];
    overlong.push(b'\n');
    let mut reader = BufReader::new(overlong.as_slice());
    let mut buf = Vec::new();
    let outcome = read_bounded_line(&mut reader, &mut buf, MAX_IPC_LINE_LENGTH)
        .await
        .expect("read overlong");
    assert!(
        matches!(outcome, ReadLineOutcome::TooLarge { .. }),
        "limit+1 frame must be rejected before allocating beyond bound: {outcome:?}"
    );
    assert!(
        buf.len() < MAX_IPC_LINE_LENGTH,
        "buffer must never exceed the bound: len={}",
        buf.len()
    );
}

#[tokio::test]
async fn unterminated_stream_reports_incomplete_eof() {
    let mut reader = BufReader::new(&b"{\"ok\":true}"[..]);
    let mut buf = Vec::new();
    let outcome = read_bounded_line(&mut reader, &mut buf, MAX_IPC_LINE_LENGTH)
        .await
        .expect("read incomplete");
    assert_eq!(outcome, ReadLineOutcome::IncompleteEof);
}

#[tokio::test]
async fn overlong_without_newline_stops_before_bound_with_unread_remainder() {
    let data = vec![b'x'; MAX_IPC_LINE_LENGTH * 3];
    let mut reader = BufReader::new(data.as_slice());
    let mut buf = Vec::new();
    let outcome = read_bounded_line(&mut reader, &mut buf, MAX_IPC_LINE_LENGTH)
        .await
        .expect("read overlong stream");
    assert_eq!(
        outcome,
        ReadLineOutcome::TooLarge {
            newline_consumed: false
        }
    );
    assert!(buf.len() < MAX_IPC_LINE_LENGTH);
}

#[tokio::test]
async fn reads_multiple_lines_sequentially() {
    let data = b"{\"event\":\"inbound\"}\n{\"ok\":true}\n";
    let mut reader = BufReader::new(&data[..]);
    let mut buf = Vec::new();

    assert_eq!(
        read_bounded_line(&mut reader, &mut buf, 1024)
            .await
            .expect("line 1"),
        ReadLineOutcome::Line
    );
    assert_eq!(buf, b"{\"event\":\"inbound\"}");

    assert_eq!(
        read_bounded_line(&mut reader, &mut buf, 1024)
            .await
            .expect("line 2"),
        ReadLineOutcome::Line
    );
    assert_eq!(buf, b"{\"ok\":true}");

    assert_eq!(
        read_bounded_line(&mut reader, &mut buf, 1024)
            .await
            .expect("eof"),
        ReadLineOutcome::Eof
    );
}
