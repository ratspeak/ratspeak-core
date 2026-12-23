//! The identity session and runtime run a piece of work belongs to. Work the
//! runtime starts for a session carries it, and the host drops any event whose
//! session has ended, so one identity's late work never reaches another's apps.

use std::future::Future;

/// An identity session (`igen`) and the runtime run within it (`rgen`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    pub igen: u64,
    pub rgen: u64,
}

tokio::task_local! {
    static SESSION: Session;
    static CLIENT: u64;
}

/// Runs `work` for the app connection `client`.
pub fn for_client<F: Future>(client: u64, work: F) -> impl Future<Output = F::Output> {
    CLIENT.scope(client, work)
}

/// The app connection the current task answers, if any.
pub fn client() -> Option<u64> {
    CLIENT.try_with(|client| *client).ok()
}

/// Runs `work` as part of `session`.
pub fn scope<F: Future>(session: Session, work: F) -> impl Future<Output = F::Output> {
    SESSION.scope(session, work)
}

/// The session the current task works for, if any.
pub fn current() -> Option<Session> {
    SESSION.try_with(|session| *session).ok()
}

/// `tokio::spawn`, keeping the current task's session.
pub fn spawn<F>(work: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match current() {
        Some(session) => tokio::spawn(SESSION.scope(session, work)),
        None => tokio::spawn(work),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spawned_work_keeps_its_session_and_unscoped_work_has_none() {
        let session = Session { igen: 4, rgen: 2 };
        let inner = scope(session, async { spawn(async { current() }).await.unwrap() }).await;
        assert_eq!(inner, Some(session));
        assert_eq!(spawn(async { current() }).await.unwrap(), None);
        assert_eq!(
            scope(session, async {
                tokio::spawn(async { current() }).await.unwrap()
            })
            .await,
            None
        );
    }
}
