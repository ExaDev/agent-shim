//! Taking connections off a listening socket for as long as it is open.

use std::io;
use std::time::Duration;

/// How long a listener waits after a failed accept before it tries again.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);

/// The next connection `accept` gives. A failed accept is never the listener's end: the system refuses one when the process is out of file descriptors, or when a peer left before it was taken, and the listening socket stays open and usable. The wait between attempts keeps a lack of descriptors, which leaves the connection pending, from spinning.
pub(crate) async fn accepted<T, Fut>(mut accept: impl FnMut() -> Fut) -> T
where
    Fut: Future<Output = io::Result<T>>,
{
    loop {
        match accept().await {
            Ok(connection) => return connection,
            Err(_) => tokio::time::sleep(ACCEPT_RETRY_DELAY).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_accept_does_not_end_the_listener() {
        let mut attempts = 0;
        let taken = accepted(|| {
            attempts += 1;
            let attempt = attempts;
            async move {
                if attempt < 3 {
                    Err(io::Error::other("too many open files"))
                } else {
                    Ok(attempt)
                }
            }
        })
        .await;
        assert_eq!(taken, 3);
    }
}
