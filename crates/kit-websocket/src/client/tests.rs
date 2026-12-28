use std::{
    pin::Pin,
    task::{Context, Poll},
};

use tokio::io::{DuplexStream, ReadBuf, duplex};
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

use super::*;

type Server = WebSocketStream<DuplexStream>;

struct Test {
    server: Server,
    client: Client,
    end: tokio::task::JoinHandle<(Link, End)>,
}

/// One connection of `link` to a server that the test plays.
async fn serve(
    mut link: Link,
    first: Vec<Frame>,
) -> (Server, tokio::task::JoinHandle<(Link, End)>) {
    let (near, far) = duplex(64 * 1_024);
    let server = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
    let end = tokio::spawn(async move {
        let end = link.serve(near, first, "example.com").await;
        (link, end)
    });
    (server, end)
}

async fn start(options: SocketOptions) -> Test {
    let (link, client) = Link::new(options);
    let (server, end) = serve(link, Vec::new()).await;
    let mut test = Test {
        server,
        client,
        end,
    };
    assert_eq!(test.client.next().await, Ok(SocketEvent::Connected));
    test
}

impl Test {
    async fn says(&mut self, text: &str) {
        self.server.send(Message::text(text)).await.unwrap();
    }

    async fn ended(self) -> End {
        self.end.await.unwrap().1
    }
}

fn text(text: &str) -> Result<SocketEvent, SocketStopped> {
    Ok(SocketEvent::Message(Frame::text(text)))
}

#[tokio::test(start_paused = true)]
async fn messages_go_both_ways_in_order() {
    let (link, mut client) = Link::new(SocketOptions::default());
    let first = vec![Frame::text("sign in"), Frame::text("subscribe")];
    let (mut server, _end) = serve(link, first).await;
    assert_eq!(
        client.send(Frame::text("early")),
        Err(SendError::NotConnected)
    );
    server.send(Message::text("one")).await.unwrap();
    server.send(Message::binary(vec![2])).await.unwrap();
    assert_eq!(client.next().await, Ok(SocketEvent::Connected));
    client.send(Frame::text("more")).unwrap();
    for sent in ["sign in", "subscribe", "more"] {
        assert_eq!(server.next().await.unwrap().unwrap(), Message::text(sent));
    }
    assert_eq!(client.next().await, text("one"));
    let binary = SocketEvent::Message(Frame::Binary(vec![2]));
    assert_eq!(client.next().await, Ok(binary));
}

#[tokio::test(start_paused = true)]
async fn a_second_connection_says_that_messages_are_missing() {
    let (link, mut client) = Link::new(SocketOptions::default());
    let (server, end) = serve(link, Vec::new()).await;
    assert_eq!(client.next().await, Ok(SocketEvent::Connected));
    drop(server);
    let (mut link, _) = end.await.unwrap();
    link.lost(LostReason::Broken, Duration::ZERO).await.unwrap();
    // Written while the application did not know of the loss yet.
    for _ in 0..OUTGOING {
        client.send(Frame::text("late")).unwrap();
    }
    assert_eq!(client.send(Frame::text("late")), Err(SendError::Full));
    let (mut server, _end) = serve(link, Vec::new()).await;
    server.send(Message::text("new")).await.unwrap();
    assert!(matches!(client.next().await, Ok(SocketEvent::Lost { .. })));
    assert_eq!(client.next().await, Ok(SocketEvent::Connected));
    assert_eq!(client.next().await, Ok(SocketEvent::Resync));
    assert_eq!(client.next().await, text("new"));
    client.send(Frame::text("now")).unwrap();
    assert_eq!(server.next().await.unwrap().unwrap(), Message::text("now"));
}

#[tokio::test(start_paused = true)]
async fn a_quiet_server_is_pinged_and_then_given_up() {
    let started = Instant::now();
    let mut test = start(SocketOptions::default()).await;
    // It answers two pings, and then hangs.
    for _ in 0..2 {
        let ping = test.server.next().await.unwrap().unwrap();
        assert!(matches!(ping, Message::Ping(_)), "{ping:?}");
        test.server.flush().await.unwrap();
    }
    // The connection stays open on both sides meanwhile.
    let Test {
        server,
        end,
        client: _client,
    } = test;
    assert_eq!(end.await.unwrap().1, End::Lost(LostReason::Silent));
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(100), "{took:?}");
    assert!(took < Duration::from_secs(102), "{took:?}");
    drop(server);
}

#[tokio::test(start_paused = true)]
async fn a_sign_of_life_can_be_a_message() {
    let options = SocketOptions {
        ping: Some(Frame::text("ping")),
        ..SocketOptions::default()
    };
    let mut test = start(options).await;
    let sign = test.server.next().await.unwrap().unwrap();
    assert_eq!(sign, Message::text("ping"));
}

/// A server that always has another message ready, and notes what it gets.
struct Flood(mpsc::UnboundedSender<u8>);

impl AsyncRead for Flood {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        while buf.remaining() >= 4 {
            buf.put_slice(b"\x81\x02hi");
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Flood {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        // The first byte of a frame says what it is.
        let _ = self.0.send(buf[0]);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn a_stream_without_a_pause_delays_neither_pings_nor_messages() {
    let options = SocketOptions {
        ping_every: Duration::from_millis(300),
        ..SocketOptions::default()
    };
    let (mut link, mut client) = Link::new(options);
    let (written, mut frames) = mpsc::unbounded_channel();
    tokio::spawn(async move { link.serve(Flood(written), Vec::new(), "example.com").await });
    assert_eq!(client.next().await, Ok(SocketEvent::Connected));
    client.send(Frame::text("hello")).unwrap();
    tokio::spawn(async move { while client.next().await.is_ok() {} });
    let mut next = async || {
        timeout(Duration::from_secs(10), frames.recv())
            .await
            .unwrap()
    };
    assert_eq!(next().await, Some(0x81), "the message");
    assert_eq!(next().await, Some(0x89), "a ping");
}

#[tokio::test(start_paused = true)]
async fn a_slow_application_loses_the_connection_and_no_event() {
    let options = SocketOptions {
        queue: 2,
        ..SocketOptions::default()
    };
    let mut test = start(options).await;
    for message in ["1", "2", "3"] {
        test.says(message).await;
    }
    let Test {
        mut client, end, ..
    } = test;
    assert_eq!(end.await.unwrap().1, End::Lost(LostReason::TooSlow));
    // The third is lost, and that is what the end says.
    assert_eq!(client.next().await, text("1"));
    assert_eq!(client.next().await, text("2"));
}

#[tokio::test(start_paused = true)]
async fn an_application_that_is_always_too_slow_does_not_get_new_time() {
    let options = SocketOptions {
        queue: 10,
        ..SocketOptions::default()
    };
    let Test {
        server,
        mut client,
        end,
    } = start(options).await;
    let (mut out, _back) = server.split();
    tokio::spawn(async move {
        while out.send(Message::text("tick")).await.is_ok() {
            sleep(Duration::from_millis(500)).await;
        }
    });
    // It never waits as long as the patience for one message.
    tokio::spawn(async move {
        while client.next().await.is_ok() {
            sleep(Duration::from_secs(1)).await;
        }
    });
    assert_eq!(end.await.unwrap().1, End::Lost(LostReason::TooSlow));
}

#[tokio::test(start_paused = true)]
async fn the_bytes_that_wait_are_bounded() {
    let options = SocketOptions {
        queue_bytes: 10,
        ..SocketOptions::default()
    };
    let mut test = start(options.clone()).await;
    // Larger than all the room, and alone.
    test.says("more than ten bytes").await;
    assert_eq!(test.client.next().await, text("more than ten bytes"));
    test.says("six by").await;
    test.says("five.").await;
    let started = Instant::now();
    let (_, end) = test.end.await.unwrap();
    assert_eq!(end, End::Lost(LostReason::TooSlow));
    assert_eq!(started.elapsed(), options.patience);
}

#[tokio::test(start_paused = true)]
async fn the_end_says_why() {
    let mut test = start(SocketOptions::default()).await;
    let close = CloseFrame {
        code: CloseCode::Away,
        reason: "restart".into(),
    };
    test.server.close(Some(close)).await.unwrap();
    // The answer to it arrives, so the server sees a clean end.
    assert!(matches!(
        test.server.next().await,
        Some(Ok(Message::Close(_)))
    ));
    assert!(test.server.next().await.is_none());
    let code = Some(1001);
    assert_eq!(test.ended().await, End::Lost(LostReason::Closed { code }));

    let test = start(SocketOptions::default()).await;
    drop(test.server);
    let (_, end) = test.end.await.unwrap();
    assert_eq!(end, End::Lost(LostReason::Broken));

    let options = SocketOptions {
        max_message: 10,
        ..SocketOptions::default()
    };
    let mut test = start(options).await;
    test.says("more than ten bytes").await;
    assert_eq!(test.ended().await, End::Lost(LostReason::TooLarge));
}

#[tokio::test(start_paused = true)]
async fn dropping_the_socket_says_goodbye() {
    let Test {
        mut server,
        client,
        end,
    } = start(SocketOptions::default()).await;
    drop(client);
    assert!(matches!(server.next().await, Some(Ok(Message::Close(_)))));
    assert_eq!(end.await.unwrap().1, End::Dropped);
}

#[test]
fn waits_grow_until_a_connection_lasts() {
    let retry = (Duration::from_secs(1), Duration::from_secs(60));
    let waits = |failures, lasted| {
        let mut backoff = Backoff { retry, failures };
        (backoff.after(lasted), backoff.failures)
    };
    let short = STEADY - Duration::from_secs(1);
    for (failures, longest) in [(0, 1), (1, 2), (3, 8), (6, 60), (u32::MAX, 60)] {
        let longest = Duration::from_secs(longest);
        let all: Vec<_> = (0..50).map(|_| waits(failures, short)).collect();
        let next = failures.saturating_add(1);
        assert!(
            all.iter()
                .all(|(w, f)| *w <= longest && *w >= longest / 2 && *f == next)
        );
        assert!(all.iter().any(|(w, _)| *w != all[0].0));
    }
    let (wait, failures) = waits(20, STEADY);
    assert!(wait <= Duration::from_secs(1) && failures == 1);
}

#[test]
fn options_stay_within_their_limits() {
    let least = SocketOptions {
        ping_every: Duration::ZERO,
        silence: Duration::ZERO,
        queue: 0,
        patience: Duration::ZERO,
        retry: (Duration::ZERO, Duration::ZERO),
        ..SocketOptions::default()
    }
    .within_limits();
    let second = Duration::from_secs(1);
    assert_eq!((least.ping_every, least.silence), (second, 2 * second));
    let tenth = Duration::from_millis(100);
    assert_eq!((least.queue, least.retry), (1, (tenth, tenth)));
    let most = SocketOptions {
        ping_every: Duration::MAX,
        silence: Duration::MAX,
        queue: usize::MAX,
        patience: Duration::MAX,
        retry: (Duration::MAX, Duration::MAX),
        ..SocketOptions::default()
    }
    .within_limits();
    assert_eq!((most.ping_every, most.silence), (DAY / 2, DAY));
    assert_eq!((most.queue, most.patience), (1_000_000, DAY));
    assert_eq!(most.retry, (DAY, DAY));
}

#[test]
fn debug_shows_no_secret() {
    let opening = Opening::new("wss://example.com/key-secret?token=secret")
        .header(
            kit_egress::header::AUTHORIZATION,
            HeaderValue::from_static("secret"),
        )
        .send(Frame::text("secret"));
    let shown = format!("{opening:?}");
    assert!(
        shown.contains("example.com") && !shown.contains("secret"),
        "{shown}"
    );
}
