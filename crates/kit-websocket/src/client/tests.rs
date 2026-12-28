use tokio::io::{DuplexStream, duplex};
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

use super::*;

type Server = WebSocketStream<DuplexStream>;

struct Test {
    server: Server,
    client: Client,
    end: tokio::task::JoinHandle<(Link, End)>,
}

fn link(options: SocketOptions) -> (Link, Client) {
    let (events, told) = mpsc::channel(options.queue);
    let (sender, outgoing) = mpsc::channel(OUTGOING);
    let link = Link {
        events,
        outgoing,
        options,
        connection: 0,
    };
    let client = Client {
        events: told,
        outgoing: sender,
        connection: None,
    };
    (link, client)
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
    let (link, client) = link(options);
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
    let (link, mut client) = link(SocketOptions::default());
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
    let (link, mut client) = link(SocketOptions::default());
    let (server, end) = serve(link, Vec::new()).await;
    assert_eq!(client.next().await, Ok(SocketEvent::Connected));
    drop(server);
    let (link, _) = end.await.unwrap();
    // Written while the application did not know of the loss yet.
    client.send(Frame::text("late")).unwrap();
    let (mut server, _end) = serve(link, Vec::new()).await;
    server.send(Message::text("new")).await.unwrap();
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

#[tokio::test(start_paused = true)]
async fn a_stream_without_a_pause_delays_neither_pings_nor_messages() {
    let test = start(SocketOptions::default()).await;
    let (mut out, mut back) = test.server.split();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(1)).await;
            if out.send(Message::text("tick")).await.is_err() {
                return;
            }
        }
    });
    let mut client = test.client;
    client.send(Frame::text("hello")).unwrap();
    tokio::spawn(async move { while client.next().await.is_ok() {} });
    assert_eq!(back.next().await.unwrap().unwrap(), Message::text("hello"));
    let ping = timeout(Duration::from_secs(21), back.next()).await.unwrap();
    assert!(matches!(ping, Some(Ok(Message::Ping(_)))));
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
async fn the_end_says_why() {
    let mut test = start(SocketOptions::default()).await;
    let close = CloseFrame {
        code: CloseCode::Away,
        reason: "restart".into(),
    };
    test.server.close(Some(close)).await.unwrap();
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
fn waits_grow_to_the_longest_and_differ() {
    let (link, _client) = link(SocketOptions::default());
    let mut driver = Driver {
        egress: Egress::new(kit_egress::EgressConfig::default()).unwrap(),
        endpoint: Opening::new("wss://example.com"),
        link,
        failures: 0,
    };
    for (failures, longest) in [(0, 1), (1, 2), (3, 8), (6, 60), (u32::MAX, 60)] {
        driver.failures = failures;
        let longest = Duration::from_secs(longest);
        let waits: Vec<_> = (0..50).map(|_| driver.wait()).collect();
        assert!(waits.iter().all(|w| *w <= longest && *w >= longest / 2));
        assert!(waits.iter().any(|w| *w != waits[0]));
    }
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
