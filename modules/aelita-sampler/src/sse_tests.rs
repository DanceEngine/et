#![allow(
    clippy::absolute_paths,
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::let_underscore_must_use,
    clippy::clone_on_ref_ptr,
    clippy::print_stderr,
    clippy::print_stdout,
    clippy::needless_collect
)]
use super::*;
use futures::{StreamExt, TryStreamExt, stream};

async fn parse_chunks(chunks: Vec<Bytes>) -> Result<Vec<SseEvent>, SseError<reqwest::Error>> {
    let chunks = chunks.into_iter().map(Ok::<_, reqwest::Error>);
    SseStream::new(stream::iter(chunks)).try_collect().await
}

#[test]
fn event_data_limit_includes_inserted_newlines() {
    let mut acc = Accumulator::new();
    let first_line = Bytes::from("x".repeat(MAX_EVENT_DATA - 2));

    acc.push_data::<reqwest::Error>(first_line).unwrap();
    acc.push_data::<reqwest::Error>(Bytes::from_static(b"y"))
        .unwrap();
    assert_eq!(acc.data.len(), Some(MAX_EVENT_DATA));

    let error = acc.push_data::<reqwest::Error>(Bytes::new()).unwrap_err();
    assert!(matches!(
        error,
        SseError::BufferOverflow { limit } if limit == MAX_EVENT_DATA
    ));
    assert_eq!(acc.data.len(), Some(MAX_EVENT_DATA));
}

#[tokio::test]
async fn rejects_oversized_event_split_across_small_chunks() {
    const DATA_PER_CHUNK: usize = 1024 * 1024;

    let chunk = Bytes::from(format!("data:{}\n", "x".repeat(DATA_PER_CHUNK)));
    assert!(chunk.len() < MAX_BUFFER);

    let chunks = (0..11).map(|_| Ok::<_, reqwest::Error>(chunk.clone()));
    let mut sse = SseStream::new(stream::iter(chunks));

    let error = sse.next().await.unwrap().unwrap_err();
    assert!(matches!(
        error,
        SseError::BufferOverflow { limit } if limit == MAX_EVENT_DATA
    ));
    assert!(sse.next().await.is_none());
}

#[tokio::test]
async fn accepts_cr_lf_and_crlf_across_chunk_boundaries() {
    let events = parse_chunks(vec![
        Bytes::from_static(b"data: one\r"),
        Bytes::from_static(b"\rdata: two\r"),
        Bytes::from_static(b"\n\r\n"),
    ])
    .await
    .unwrap();

    assert_eq!(
        events
            .iter()
            .map(|event| event.data_str().unwrap())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
}

#[tokio::test]
async fn strips_one_leading_bom_split_across_chunks() {
    let events = parse_chunks(vec![
        Bytes::from_static(b"\xEF"),
        Bytes::from_static(b"\xBB"),
        Bytes::from_static(b"\xBFdata: ok\n\n"),
    ])
    .await
    .unwrap();

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data_str().unwrap(), "ok");
}

#[tokio::test]
async fn dispatches_events_containing_empty_data_fields() {
    let events = parse_chunks(vec![Bytes::from_static(b"data:\n\ndata:\ndata:\n\n")])
        .await
        .unwrap();

    assert_eq!(
        events
            .iter()
            .map(|event| event.data_str().unwrap())
            .collect::<Vec<_>>(),
        ["", "\n"]
    );
}

#[tokio::test]
async fn discards_an_event_not_closed_by_a_blank_line_at_eof() {
    let events = parse_chunks(vec![Bytes::from_static(b"data: incomplete\n")])
        .await
        .unwrap();

    assert!(events.is_empty());
}

#[tokio::test]
async fn treats_a_trailing_cr_as_a_line_ending_at_eof() {
    let events = parse_chunks(vec![Bytes::from_static(b"data: complete\r\r")])
        .await
        .unwrap();

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data_str().unwrap(), "complete");
}

#[tokio::test]
async fn accepts_a_large_transport_chunk_made_of_bounded_lines() {
    let comment = vec![b'x'; MAX_BUFFER / 2];
    let mut payload = Vec::with_capacity(MAX_BUFFER + 32);
    for _ in 0..2 {
        payload.push(b':');
        payload.extend_from_slice(&comment);
        payload.push(b'\n');
    }
    payload.extend_from_slice(b"data: ok\n\n");
    assert!(payload.len() > MAX_BUFFER);

    let events = parse_chunks(vec![Bytes::from(payload)]).await.unwrap();

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data_str().unwrap(), "ok");
}

#[tokio::test]
async fn keeps_last_event_id_and_retry_across_event_blocks() {
    let events = parse_chunks(vec![Bytes::from_static(
        b"id: 7\nretry: 250\n\ndata: one\n\ndata: two\n\nid:\nretry: +1\ndata: three\n\n",
    )])
    .await
    .unwrap();

    assert_eq!(events.len(), 3);
    assert_eq!(events[0].id.as_deref(), Some("7"));
    assert_eq!(events[1].id.as_deref(), Some("7"));
    assert_eq!(events[2].id.as_deref(), Some(""));
    assert!(events.iter().all(|event| event.retry == Some(250)));
}

#[tokio::test]
async fn single_line_event_slices_incoming_chunk_zero_copy() {
    let chunk = Bytes::from_static(b"data: {\"delta\":\"zero\"}\n\n");
    let base_ptr = chunk.as_ptr() as usize;
    let base_end = base_ptr + chunk.len();

    let events = parse_chunks(vec![chunk]).await.unwrap();
    assert_eq!(events.len(), 1);
    let data_ptr = events[0].data.as_ptr() as usize;
    assert!(
        data_ptr >= base_ptr && data_ptr + events[0].data.len() <= base_end,
        "single-line SSE data must zero-copy alias the incoming Bytes chunk"
    );
    assert_eq!(events[0].data_str().unwrap(), "{\"delta\":\"zero\"}");
}

#[tokio::test]
async fn rejects_oversized_chunk_after_partial_line_and_accepts_bounded_lines() {
    let mut sse = SseStream::new(stream::iter([
        Ok::<_, reqwest::Error>(Bytes::from_static(b"data: head")),
        Ok(Bytes::from(vec![b'x'; MAX_BUFFER + 64])),
    ]));
    let err = sse.next().await.unwrap().unwrap_err();
    assert!(matches!(err, SseError::BufferOverflow { limit } if limit == MAX_BUFFER));
    assert!(sse.next().await.is_none());

    let comment = vec![b'c'; MAX_BUFFER / 2];
    let mut big = Vec::with_capacity(MAX_BUFFER + 64);
    big.extend_from_slice(b"-part2\n\n");
    for _ in 0..2 {
        big.push(b':');
        big.extend_from_slice(&comment);
        big.push(b'\n');
    }
    big.extend_from_slice(b"data: tail\n\n");
    assert!(big.len() > MAX_BUFFER);

    let events = parse_chunks(vec![Bytes::from_static(b"data: part1"), Bytes::from(big)])
        .await
        .unwrap();
    let texts: Vec<_> = events.iter().map(|e| e.data_str().unwrap()).collect();
    assert_eq!(texts, ["part1-part2", "tail"]);
}
