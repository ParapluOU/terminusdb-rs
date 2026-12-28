//! One question for every database of an organization: which of you changed?
//!
//! The diff log answers for one namespace, so without this each namespace has a
//! poll of its own, and the traffic is the number of databases times how often
//! each is asked. With a database per document that is the whole load of a
//! server: 555 of them, each due once a second, kept one at its limit with
//! nobody working, and nearly every answer was that nothing happened.
//!
//! A server with the `moves` extension holds one request open until some
//! database is written, and names it. [`Follower`] keeps that request, one per
//! organization, and wakes the diff-log poll of the namespaces it concerns.
//! **It only decides when a poll happens.** What happened is still read from
//! the diff log, in order and with parents, so a move that is reported twice or
//! for nothing costs a poll and cannot make the cache wrong.
//!
//! What it must not do is let a poll wait for news that cannot come. So
//! [`Wake::is_live`] is true only while the request is being answered; as soon
//! as it is not, every namespace goes back to its own interval. And because a
//! server cannot see another process that writes the same store, each namespace
//! is still asked now and then: `[capture].sweep_interval_ms`.

use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use serde::Deserialize;
use tokio::sync::watch;

/// How long the server is asked to hold a request, and how much longer an
/// answer may take before the connection is taken for dead.
const HOLD: Duration = Duration::from_secs(25);
const GRACE: Duration = Duration::from_secs(10);

/// How often a server that has no such endpoint is asked whether it has one
/// now: it is upgraded under us.
const ABSENT_ASKED_AGAIN: Duration = Duration::from_secs(60);
const FAILED_ASKED_AGAIN: Duration = Duration::from_secs(1);

/// Why a namespace should look at its diff log now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Its database was written.
    Moved,
    /// We may have missed something, as every namespace may. Not all of them
    /// at once: each within the interval it would have been polled at.
    Unsure,
}

/// What a namespace is told.
#[derive(Clone, Copy, Debug)]
struct News {
    count: u64,
    reason: Reason,
}

/// A namespace's end of a [`Follower`].
pub struct Wake {
    live: watch::Receiver<bool>,
    news: watch::Receiver<News>,
}

impl Wake {
    /// Whether a change would be reported. While it is not, poll.
    pub fn is_live(&self) -> bool {
        *self.live.borrow()
    }

    /// Everything until now is about to be looked at.
    pub fn seen(&mut self) {
        self.news.borrow_and_update();
    }

    /// Wait for something that came after the last [`Wake::seen`].
    pub async fn news(&mut self) -> Reason {
        if self.news.changed().await.is_err() {
            // The follower is gone and so is whoever polls; be a plain sleep.
            std::future::pending::<()>().await;
        }
        self.news.borrow_and_update().reason
    }
}

/// Follows one organization of one server.
pub struct Follower {
    live: watch::Sender<bool>,
    databases: DashMap<String, watch::Sender<News>>,
}

#[derive(Deserialize, Debug)]
struct Moved {
    epoch: String,
    position: u64,
    reset: bool,
    databases: Vec<String>,
}

enum Failed {
    /// This server does not do this.
    Absent,
    Now(anyhow::Error),
}

impl Follower {
    fn new() -> Self {
        Self {
            live: watch::channel(false).0,
            databases: DashMap::new(),
        }
    }

    /// Start following `org`.
    pub fn start(
        http: reqwest::Client,
        upstream: &url::Url,
        user: String,
        pass: String,
        org: &str,
    ) -> Arc<Self> {
        let follower = Arc::new(Self::new());
        let mut endpoint = upstream.clone();
        if let Ok(mut path) = endpoint.path_segments_mut() {
            path.clear().extend(["api", "v1", "feed", "moves", org]);
        }
        // Weak, so that it ends with the last one who listens.
        let following = Arc::downgrade(&follower);
        let org = org.to_string();
        tokio::spawn(async move {
            let mut at: Option<(String, u64)> = None;
            loop {
                let asked = ask(&http, &endpoint, &user, &pass, at.as_ref()).await;
                let Some(follower) = following.upgrade() else {
                    return;
                };
                let pause = match asked {
                    Ok(moved) => {
                        at = Some((moved.epoch.clone(), moved.position));
                        if !follower.is_live() {
                            tracing::info!(%org, "one request follows every database of this organization");
                        }
                        follower.told(&moved);
                        Duration::ZERO
                    }
                    Err(failed) => {
                        if follower.is_live() {
                            tracing::warn!(%org, "lost sight of this organization; each database is polled");
                        }
                        follower.lost();
                        match failed {
                            Failed::Absent => ABSENT_ASKED_AGAIN,
                            Failed::Now(error) => {
                                tracing::debug!(%org, %error, "could not ask which databases moved");
                                FAILED_ASKED_AGAIN
                            }
                        }
                    }
                };
                drop(follower);
                tokio::time::sleep(pause).await;
            }
        });
        follower
    }

    /// Listen for one database.
    pub fn wake(&self, db: &str) -> Wake {
        let news = self
            .databases
            .entry(db.to_string())
            .or_insert_with(|| {
                let quiet = News {
                    count: 0,
                    reason: Reason::Unsure,
                };
                watch::channel(quiet).0
            })
            .subscribe();
        Wake {
            live: self.live.subscribe(),
            news,
        }
    }

    fn is_live(&self) -> bool {
        *self.live.borrow()
    }

    fn told(&self, moved: &Moved) {
        if moved.reset {
            // Live first: who is woken decides by it how long to wait next.
            self.live.send_replace(true);
            self.everyone();
        } else {
            for db in &moved.databases {
                if let Some(news) = self.databases.get(db) {
                    tell(&news, Reason::Moved);
                }
            }
            if !self.is_live() {
                // An answer after a failure, of the same process: what moved in
                // between was named just now.
                self.live.send_replace(true);
            }
        }
    }

    fn lost(&self) {
        if self.live.send_replace(false) {
            // They wait for news that will not come.
            self.everyone();
        }
    }

    fn everyone(&self) {
        // Those whose namespace is no longer followed are forgotten here.
        self.databases.retain(|_, news| news.receiver_count() > 0);
        for news in self.databases.iter() {
            tell(&news, Reason::Unsure);
        }
    }
}

fn tell(news: &watch::Sender<News>, reason: Reason) {
    news.send_modify(|last| {
        last.count += 1;
        last.reason = reason;
    });
}

async fn ask(
    http: &reqwest::Client,
    endpoint: &url::Url,
    user: &str,
    pass: &str,
    at: Option<&(String, u64)>,
) -> Result<Moved, Failed> {
    let mut endpoint = endpoint.clone();
    endpoint
        .query_pairs_mut()
        .append_pair("wait", &HOLD.as_secs().to_string());
    if let Some((epoch, after)) = at {
        endpoint
            .query_pairs_mut()
            .append_pair("epoch", epoch)
            .append_pair("after", &after.to_string());
    }
    let response = http
        .get(endpoint)
        .basic_auth(user, Some(pass))
        .timeout(HOLD + GRACE)
        .send()
        .await
        .map_err(|error| Failed::Now(error.into()))?;
    let status = response.status();
    if matches!(status.as_u16(), 404 | 405) {
        return Err(Failed::Absent);
    }
    if !status.is_success() {
        return Err(Failed::Now(anyhow::anyhow!("answered {status}")));
    }
    response.json().await.map_err(|error| {
        if error.is_decode() {
            // Something answers here, and it is not this.
            Failed::Absent
        } else {
            Failed::Now(error.into())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(reset: bool, databases: &[&str]) -> Moved {
        Moved {
            epoch: "e".into(),
            position: 1,
            reset,
            databases: databases.iter().map(ToString::to_string).collect(),
        }
    }

    async fn news(wake: &mut Wake) -> Option<Reason> {
        tokio::time::timeout(Duration::from_millis(20), wake.news())
            .await
            .ok()
    }

    #[tokio::test]
    async fn only_who_moved_is_woken() {
        let follower = Follower::new();
        let (mut a, mut b) = (follower.wake("a"), follower.wake("b"));
        follower.told(&moved(true, &[]));
        assert_eq!(Some(Reason::Unsure), news(&mut a).await);
        assert_eq!(Some(Reason::Unsure), news(&mut b).await);

        follower.told(&moved(false, &["a", "nobody follows this"]));
        assert_eq!(Some(Reason::Moved), news(&mut a).await);
        assert_eq!(None, news(&mut b).await);
        assert_eq!(None, news(&mut a).await);
    }

    #[tokio::test]
    async fn a_move_while_the_log_is_read_is_not_lost() {
        let follower = Follower::new();
        let mut a = follower.wake("a");
        a.seen();
        // Here the diff log is being read.
        follower.told(&moved(false, &["a"]));
        assert_eq!(Some(Reason::Moved), news(&mut a).await);
    }

    #[tokio::test]
    async fn losing_the_server_wakes_everyone_once() {
        let follower = Follower::new();
        let mut a = follower.wake("a");
        assert!(!a.is_live());
        follower.told(&moved(true, &[]));
        a.seen();
        assert!(a.is_live());
        follower.lost();
        assert!(!a.is_live());
        assert_eq!(Some(Reason::Unsure), news(&mut a).await);
        follower.lost();
        assert_eq!(None, news(&mut a).await);
    }

    #[tokio::test]
    async fn a_database_nobody_follows_any_more_is_forgotten() {
        let follower = Follower::new();
        drop(follower.wake("a"));
        let _b = follower.wake("b");
        follower.told(&moved(true, &[]));
        assert_eq!(1, follower.databases.len());
    }
}
