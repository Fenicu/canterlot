use super::*;
use tokio::io::AsyncReadExt;

#[tokio::test]
async fn compact_flush_resumes_only_the_unwritten_suffix() {
    // Малый буфер моделирует короткую запись AsyncWrite. Одиночный кадр
    // такого размера в пустой системной трубе записывается атомарно.
    const CAPACITY: usize = 8;
    let (writer, mut peer) = duplex(CAPACITY);
    let (_stdout, reader) = duplex(CAPACITY);
    let mut rpc = channel(writer, reader);
    let id = crate::adapter::pi::input::compact_id(uuid::Uuid::nil(), 1);
    let frame = json!({"id": id, "type": "compact"});
    let expected = format!("{frame}\n");
    rpc.write_raw(&frame).unwrap();

    let mut prefix = [0; CAPACITY];
    tokio::select! {
        biased;
        result = peer.read(&mut prefix) => panic!("read before flush: {result:?}"),
        () = std::future::ready(()) => {}
    }
    tokio::select! {
        biased;
        result = rpc.flush() => panic!("tiny buffer unexpectedly accepted the frame: {result:?}"),
        () = std::future::ready(()) => {}
    }
    peer.read_exact(&mut prefix).await.unwrap();
    assert_eq!(prefix, expected.as_bytes()[..CAPACITY]);

    let ((), suffix) = tokio::join!(
        async {
            rpc.flush().await.unwrap();
            rpc.close_input().await;
        },
        async {
            let mut suffix = Vec::new();
            peer.read_to_end(&mut suffix).await.unwrap();
            suffix
        },
    );
    assert_eq!(suffix, expected.as_bytes()[CAPACITY..]);
}
