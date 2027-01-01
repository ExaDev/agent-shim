//! An answer held whole until it has been rewritten, before any of it reaches the client.

use std::collections::BTreeMap;
use std::sync::Arc;

use agent_shim_door::route::{BufferingRoutedResponse, RoutedResponse};

use crate::kept::Kept;

/// An answer whose body is rewritten to `to`, or whose rewrite fails.
fn buffered(to: Result<&'static str, &'static str>) -> (Arc<Kept>, BufferingRoutedResponse) {
    let client = Arc::new(Kept::default());
    let given = Arc::clone(&client);
    let rewrite = Arc::new(
        move |status: u16, headers: BTreeMap<String, String>, body: String| {
            assert_eq!((status, body.as_str()), (200, "first second"));
            assert_eq!(
                headers.get("content-length").map(String::as_str),
                Some("12")
            );
            let to = to.map(str::to_owned).map_err(str::to_owned);
            Box::pin(async { to }) as _
        },
    );
    (client, BufferingRoutedResponse::new(given, rewrite))
}

async fn write_whole(response: &BufferingRoutedResponse) {
    let headers = [("content-type", "text/plain"), ("content-length", "12")];
    let headers = headers.map(|(name, value)| (name.to_owned(), value.to_owned()));
    response.start(200, headers.into());
    response.write("first ".into()).await;
    response.flush();
    response.write("second".into()).await;
}

#[tokio::test]
async fn the_client_gets_nothing_until_the_whole_body_is_rewritten() {
    let (client, response) = buffered(Ok("caf\u{e9}"));
    write_whole(&response).await;
    assert!(!response.headers_sent());
    assert_eq!((client.status(), client.text()), (None, String::new()));
    response.end().await;
    assert!(response.headers_sent());
    assert_eq!(
        (client.status(), client.ended()),
        (Some(200), Some("ended"))
    );
    assert_eq!(client.text(), "caf\u{e9}");
    assert_eq!(client.header("content-length").as_deref(), Some("5"));
    assert_eq!(client.header("content-type").as_deref(), Some("text/plain"));
}

#[tokio::test]
async fn an_answer_that_cannot_be_rewritten_or_never_began_sends_nothing() {
    let (client, response) = buffered(Err("no answer"));
    write_whole(&response).await;
    response.end().await;
    assert_eq!((client.status(), client.ended()), (None, Some("destroyed")));

    let (client, response) = buffered(Ok("unused"));
    response.end().await;
    assert_eq!((client.status(), client.ended()), (None, Some("ended")));

    let (client, response) = buffered(Ok("unused"));
    write_whole(&response).await;
    response.destroy();
    assert_eq!((client.status(), client.ended()), (None, Some("destroyed")));
}
