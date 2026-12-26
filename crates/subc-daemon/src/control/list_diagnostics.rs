use std::{
    future::Future,
    sync::{Mutex, PoisonError},
    time::Duration,
};

tokio::task_local! {
    static DEADLINE: tokio::time::Instant;
}

/// All optional diagnostics in one list share a deadline, rather than spending
/// another per-module timeout for every module in a large roster.
pub(crate) async fn scope<T>(read: impl Future<Output = T>) -> T {
    within(Duration::from_millis(100), read).await
}

/// [`scope`] with another budget. A test takes a long one, so that a busy
/// computer doesn't decide what the list can read.
pub(crate) async fn within<T>(budget: Duration, read: impl Future<Output = T>) -> T {
    DEADLINE
        .scope(tokio::time::Instant::now() + budget, read)
        .await
}

pub(crate) fn deadline() -> Option<tokio::time::Instant> {
    DEADLINE.try_with(|deadline| *deadline).ok()
}

/// Read something of every module, two at a time, which is as many as the
/// readers of process resources let in. Not for reads that give up when another
/// one runs, as those of the program images do. The results are in no particular
/// order. Both run in the caller's task, so they see its deadline.
pub(crate) async fn two_at_once<T, R, Read: Future<Output = R>>(
    modules: Vec<T>,
    read: impl Fn(T) -> Read,
) -> Vec<R> {
    let waiting = Mutex::new(modules.into_iter());
    let (mut results, second) = tokio::join!(
        one_after_another(&waiting, &read),
        one_after_another(&waiting, &read)
    );
    results.extend(second);
    results
}

async fn one_after_another<T, R, Read: Future<Output = R>>(
    waiting: &Mutex<std::vec::IntoIter<T>>,
    read: &impl Fn(T) -> Read,
) -> Vec<R> {
    let mut results = Vec::new();
    loop {
        let next = waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .next();
        let Some(module) = next else {
            return results;
        };
        results.push(read(module).await);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn list_diagnostics_read_two_modules_at_a_time_within_one_budget() {
        let (running, most) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let started = tokio::time::Instant::now();
        let mut read = scope(two_at_once((0..5).collect(), |module: u64| {
            let (running, most) = (&running, &most);
            async move {
                assert_eq!(deadline(), Some(started + Duration::from_millis(100)));
                running.set(running.get() + 1);
                most.set(most.get().max(running.get()));
                // The first module is slow. The others don't wait for it.
                let takes = if module == 0 { 90 } else { 20 };
                tokio::time::sleep(Duration::from_millis(takes)).await;
                running.set(running.get() - 1);
                module
            }
        }))
        .await;
        read.sort_unstable();
        assert_eq!(read, [0, 1, 2, 3, 4]);
        assert_eq!(most.get(), 2);
        assert!(
            tokio::time::Instant::now() < started + Duration::from_millis(100),
            "one after another they take 170 ms"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn list_diagnostics_share_one_budget_and_skip_unready_readings() {
        scope(async {
            let deadline = deadline().unwrap();
            assert_eq!(
                deadline.duration_since(tokio::time::Instant::now()),
                Duration::from_millis(100)
            );
            let reading = tokio::time::timeout(
                Duration::from_secs(1),
                tokio::time::timeout_at(deadline, std::future::pending::<()>()),
            )
            .await
            .expect("a diagnostic that never returns must not hold up the list");
            assert!(reading.is_err());
            assert_eq!(
                super::deadline(),
                Some(deadline),
                "later diagnostics must not start a new budget"
            );
            assert!(tokio::time::Instant::now() >= deadline);
        })
        .await;
    }
}
