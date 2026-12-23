use super::*;

#[tokio::test]
async fn an_unscheduled_viewer_retains_short_fragments_up_to_the_byte_limit() {
    let output = ViewerOutput::default();
    let line = Bytes::from_static(b"history-line-5100\r\n");
    for _ in 0..5100 {
        assert!(output.send(Output::Data(line.clone())));
    }
    let remaining = CAPACITY - 5100 * line.len();
    assert!(output.send(Output::Data(Bytes::from(vec![0; remaining]))));
    assert!(!output.send(Output::Data(Bytes::from_static(b"overflow"))));
    let exit = Exit {
        code: Some(7),
        signal: None,
    };
    assert!(output.send(Output::Exit(exit)));

    let mut seen = Vec::new();
    loop {
        match output.recv().await {
            Output::Data(data) => seen.extend_from_slice(&data),
            Output::Exit(actual) => {
                assert_eq!(actual, exit);
                break;
            }
        }
    }
    assert_eq!(seen.len(), CAPACITY);
    assert_eq!(&seen[..CAPACITY - remaining], line.repeat(5100));
    assert!(seen[CAPACITY - remaining..].iter().all(|byte| *byte == 0));
}
