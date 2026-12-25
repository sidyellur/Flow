//! Exchange file contents with a server. Small files overlap their requests
//! so a slow connection costs a few round trips rather than one per file.
//! Larger files go one at a time afterwards. This bounds buffered data and
//! leaves each large request the whole connection before its timeout.
//!
//! Many agents can do this at once. The extra connections close as soon as
//! the overlapping pass ends, and any sign of an overloaded server ends it.
use anyhow::{ensure, Result};
use flow_client::{overloaded, Repository};
use flow_local::Store;
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
        Mutex,
    },
    thread,
    time::Duration,
};

const REQUESTS: usize = 8;
const SMALL_BYTES: usize = 512 * 1024;
const RETRIES: u32 = 5;

enum Step {
    Done,
    /// Leave this one for the sequential pass.
    Later,
}

/// Run the job for every hash and return, in order, those left to do one at
/// a time. An overloaded server leaves all remaining work. Any other failure
/// is returned once active jobs finish.
fn overlap(hashes: &[String], job: impl Fn(&str) -> Result<Step> + Sync) -> Result<Vec<&String>> {
    let (next, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
    let done: Vec<_> = hashes.iter().map(|_| AtomicBool::new(false)).collect();
    let failure = Mutex::new(None);
    let work = || {
        while !stop.load(Relaxed) {
            let index = next.fetch_add(1, Relaxed);
            let Some(hash) = hashes.get(index) else {
                break;
            };
            match job(hash) {
                Ok(Step::Done) => done[index].store(true, Relaxed),
                Ok(Step::Later) => {}
                Err(error) => {
                    stop.store(true, Relaxed);
                    if !overloaded(&error) {
                        failure.lock().unwrap().get_or_insert(error);
                    }
                }
            }
        }
    };
    thread::scope(|scope| {
        for _ in 1..hashes.len().min(REQUESTS) {
            // This thread also takes jobs, so a host at its thread limit
            // still makes progress.
            if thread::Builder::new().spawn_scoped(scope, work).is_err() {
                break;
            }
        }
        work();
    });
    if let Some(error) = failure.into_inner().unwrap() {
        return Err(error);
    }
    let left = hashes.iter().zip(done).filter(|(_, d)| !d.load(Relaxed));
    Ok(left.map(|(hash, _)| hash).collect())
}

/// Objects are named by content, so repeating a request is always safe.
fn patiently<T>(request: impl Fn() -> Result<T>) -> Result<T> {
    for attempt in 0..RETRIES {
        match request() {
            Err(error) if overloaded(&error) => {
                thread::sleep(Duration::from_millis(100 << attempt));
            }
            result => return result,
        }
    }
    request()
}

fn keep(store: &Store, hash: &str, bytes: &[u8]) -> Result<()> {
    ensure!(
        blake3::hash(bytes).to_hex().as_str() == hash,
        "Server sent corrupt file contents."
    );
    store.put_blob(bytes)?;
    Ok(())
}

/// Fetch each distinct object that isn't already known to be stored.
pub fn download<'a>(
    store: &Store,
    api: &Repository,
    mut known: HashSet<&'a String>,
    wanted: impl Iterator<Item = &'a String>,
) -> Result<()> {
    let hashes: Vec<_> = wanted.filter(|h| known.insert(h)).cloned().collect();
    for hash in &hashes {
        flow_local::validate_hash(hash)?;
    }
    let mut left = hashes.iter().collect();
    if hashes.len() > 1 {
        let extra = api.reconnect()?;
        left = overlap(&hashes, |hash| {
            // Abandon an oversized reply and ask again once nothing else is active.
            let Some(bytes) = extra.blob_within(hash, SMALL_BYTES)? else {
                return Ok(Step::Later);
            };
            keep(store, hash, &bytes)?;
            Ok(Step::Done)
        })?;
    }
    for hash in left {
        keep(store, hash, &patiently(|| api.blob(hash))?)?;
    }
    Ok(())
}

/// Send every object. Local reads never overlap, because a background reader
/// briefly takes the exclusive checkout lock.
pub fn upload(
    api: &Repository,
    hashes: &[String],
    read: impl Fn(&str) -> Result<Vec<u8>> + Sync,
) -> Result<()> {
    let send = |api: &Repository, hash: &str, bytes| {
        ensure!(api.upload(bytes)?.hash == hash, "Server blob mismatch.");
        Ok(())
    };
    let mut left = hashes.iter().collect();
    if hashes.len() > 1 {
        let extra = api.reconnect()?;
        let reader = Mutex::new(());
        left = overlap(hashes, |hash| {
            let turn = reader.lock().unwrap();
            let bytes = read(hash)?;
            drop(turn);
            if bytes.len() > SMALL_BYTES {
                return Ok(Step::Later);
            }
            send(&extra, hash, bytes)?;
            Ok(Step::Done)
        })?;
    }
    for hash in left {
        let bytes = read(hash)?;
        patiently(|| send(api, hash, bytes.clone()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flow_client::{flow_core::ErrorResponse, ApiError};
    use std::sync::Barrier;

    fn hashes(count: usize) -> Vec<String> {
        (0..count).map(|i| i.to_string()).collect()
    }

    fn refusal(status: u16) -> anyhow::Error {
        let detail = ErrorResponse {
            code: "refused".into(),
            message: "refused".into(),
            retryable: false,
            conflicts: vec![],
        };
        ApiError { status, detail }.into()
    }

    #[test]
    fn jobs_overlap_and_deferred_work_keeps_its_order() {
        let input = hashes(REQUESTS * 3);
        // Completes only if a full set of jobs is active at the same time.
        let together = Barrier::new(REQUESTS);
        let left = overlap(&input, |hash| {
            together.wait();
            Ok(if hash.parse::<usize>()? % 5 == 0 {
                Step::Later
            } else {
                Step::Done
            })
        })
        .unwrap();
        let expected: Vec<_> = input.iter().step_by(5).collect();
        assert_eq!(left, expected);
        assert!(overlap(&[], |_| unreachable!()).unwrap().is_empty());
    }

    #[test]
    fn overload_leaves_unfinished_work_while_other_failures_end_it() {
        let input = hashes(10_000);
        let run = |status| {
            let finished = Mutex::new(HashSet::new());
            let result = overlap(&input, |hash| {
                if hash == "3" {
                    return Err(refusal(status));
                }
                thread::sleep(Duration::from_millis(1));
                finished.lock().unwrap().insert(hash.to_owned());
                Ok(Step::Done)
            });
            (result, finished.into_inner().unwrap())
        };
        for status in [429, 500, 503] {
            let (left, finished) = run(status);
            let left = left.unwrap();
            assert!(left.contains(&&input[3]) && !finished.is_empty());
            assert_eq!(left.len() + finished.len(), input.len());
            assert!(left.iter().all(|hash| !finished.contains(*hash)));
        }
        let (result, finished) = run(403);
        assert!(result.is_err() && finished.len() < input.len());
    }

    #[test]
    fn only_an_overloaded_server_is_asked_again() {
        for (status, calls) in [(500, 3), (403, 1)] {
            let tried = AtomicUsize::new(0);
            let result = patiently(|| match tried.fetch_add(1, Relaxed) {
                0 | 1 => Err(refusal(status)),
                _ => Ok(()),
            });
            assert_eq!(result.is_ok(), status == 500);
            assert_eq!(tried.into_inner(), calls);
        }
    }
}
