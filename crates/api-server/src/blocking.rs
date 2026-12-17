use std::{sync::Arc, time::Duration};

use irys_types::HttpBlockingPoolConfig;
use tokio::sync::Semaphore;

use crate::error::{ADMISSION_SATURATED_RETRY_AFTER, ApiError};

const PERMIT_WAIT: Duration = Duration::from_secs(1);
/// Unpacking computes packing entropy, so each job keeps one core busy that
/// mining could use.
const UNPACK_PERMITS: usize = 4;
/// `/internal` has its own group, so public load cannot end a follower's block stream.
const INTERNAL_PERMITS: usize = 4;
/// The cache size read before chunk admission is short. Its own group keeps chunk
/// downloads from blocking uploads.
const CACHE_SIZE_PERMITS: usize = 2;

#[derive(Clone)]
pub struct BlockingPool {
    name: &'static str,
    permits: Arc<Semaphore>,
}

impl BlockingPool {
    fn new(name: &'static str, permits: usize) -> Self {
        Self {
            name,
            permits: Arc::new(Semaphore::new(permits)),
        }
    }

    pub async fn run<F, T>(&self, work: F) -> Result<T, ApiError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let permit = tokio::time::timeout(PERMIT_WAIT, Arc::clone(&self.permits).acquire_owned())
            .await
            .map_err(|_| ApiError::Unavailable {
                err: format!("{} blocking reads are saturated", self.name),
                retry_after: ADMISSION_SATURATED_RETRY_AFTER,
            })?
            .map_err(|error| ApiError::Internal {
                err: format!("{} blocking-read permits closed: {error}", self.name),
            })?;

        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(|error| ApiError::Internal {
            err: format!("{} blocking read failed to join: {error}", self.name),
        })
    }

    #[cfg(test)]
    fn available_permits(&self) -> usize {
        self.permits.available_permits()
    }
}

/// Permit groups for blocking reads. One set serves the whole node: every HTTP
/// worker shares it.
#[derive(Clone)]
pub struct BlockingPools {
    pub chunk: BlockingPool,
    pub database: BlockingPool,
    pub state: BlockingPool,
    pub proof: BlockingPool,
    pub unpack: BlockingPool,
    pub internal: BlockingPool,
    pub cache_size: BlockingPool,
}

impl BlockingPools {
    pub fn new(config: HttpBlockingPoolConfig) -> Self {
        Self {
            chunk: BlockingPool::new("chunk", config.chunk),
            database: BlockingPool::new("database", config.database),
            state: BlockingPool::new("state", config.state),
            proof: BlockingPool::new("proof", config.proof),
            unpack: BlockingPool::new("unpack", UNPACK_PERMITS),
            internal: BlockingPool::new("internal", INTERNAL_PERMITS),
            cache_size: BlockingPool::new("cache_size", CACHE_SIZE_PERMITS),
        }
    }
}

/// Threads one HTTP worker may need when every permit lands on it. With fewer,
/// one full group would hold the threads of the others.
pub(crate) fn threads_for_all_permits(config: HttpBlockingPoolConfig) -> usize {
    [config.chunk, config.database, config.state, config.proof]
        .into_iter()
        .fold(
            UNPACK_PERMITS + INTERNAL_PERMITS + CACHE_SIZE_PERMITS,
            usize::saturating_add,
        )
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn one_each() -> BlockingPools {
        BlockingPools::new(HttpBlockingPoolConfig {
            chunk: 1,
            database: 1,
            state: 1,
            proof: 1,
        })
    }

    #[tokio::test]
    async fn a_dropped_request_keeps_its_permit_until_work_ends() {
        let pools = one_each();
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = mpsc::channel();
        let pool = pools.database.clone();
        let request = tokio::spawn(async move {
            pool.run(move || {
                started_tx.send(()).expect("signal start");
                release_rx.recv().expect("release work");
            })
            .await
        });

        started_rx.recv().await.expect("blocking work started");
        request.abort();
        tokio::task::yield_now().await;
        assert_eq!(pools.database.available_permits(), 0);

        release_tx.send(()).expect("release work");
        tokio::time::timeout(Duration::from_secs(1), async {
            while pools.database.available_permits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("permit returned after work ended");
    }

    #[tokio::test]
    async fn a_full_group_sheds_while_another_group_serves() {
        let pools = one_each();
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = mpsc::channel();
        let pool = pools.chunk.clone();
        let occupied = tokio::spawn(async move {
            pool.run(move || {
                started_tx.send(()).expect("signal start");
                release_rx.recv().expect("release work");
            })
            .await
        });
        started_rx.recv().await.expect("blocking work started");

        assert_eq!(pools.database.run(|| 7).await.expect("database group"), 7);
        let app_pool = pools.chunk.clone();
        let app = actix_web::test::init_service(
            actix_web::App::new()
                .app_data(actix_web::web::Data::new(app_pool))
                .route(
                    "/",
                    actix_web::web::get().to(
                        |pool: actix_web::web::Data<BlockingPool>| async move {
                            pool.run(|| ())
                                .await
                                .map(|()| actix_web::HttpResponse::Ok())
                        },
                    ),
                )
                .wrap(actix_web::middleware::from_fn(
                    crate::conventions::problem_layer,
                )),
        )
        .await;
        let response = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get().uri("/").to_request(),
        )
        .await;
        assert_eq!(
            response.status(),
            actix_web::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            response
                .headers()
                .get(actix_web::http::header::RETRY_AFTER)
                .expect("Retry-After"),
            "1"
        );

        release_tx.send(()).expect("release work");
        occupied
            .await
            .expect("occupier task")
            .expect("occupier work");
    }
}
