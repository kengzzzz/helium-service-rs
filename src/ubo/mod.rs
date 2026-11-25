use std::{
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use reqwest::Client;
use tokio::{sync::OnceCell, time};

use crate::{
    allowlist::Allowlist,
    cache::{Cache, CachedItem},
    config::Config,
    observability,
};

use pins::UboPins;

pub(crate) mod assets;
mod filterlist;
pub(crate) mod pins;
pub(crate) mod tags;
mod upstream;
pub(crate) mod urls;

#[derive(Clone)]
pub struct UboService {
    pub(crate) client: Client,
    pub(crate) config: Arc<Config>,
    pub(crate) allowlist: Allowlist,
    cache: Cache,
    ready: Arc<AtomicBool>,
    pins: Arc<RwLock<Arc<UboPins>>>,
    pins_resolved: Arc<OnceCell<()>>,
    raw_github_base: Arc<str>,
}

impl UboService {
    pub fn new(config: Arc<Config>) -> Self {
        Self {
            client: crate::upstream::metadata_client()
                .expect("metadata HTTP client configuration must be valid"),
            config,
            allowlist: Allowlist::default(),
            cache: Cache::default(),
            ready: Arc::new(AtomicBool::new(false)),
            pins: Arc::new(RwLock::new(Arc::new(UboPins::built_in()))),
            pins_resolved: Arc::new(OnceCell::new()),
            raw_github_base: Arc::from(pins::RAW_GITHUB_BASE),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_raw_github_base(mut self, base: &str) -> Self {
        self.raw_github_base = Arc::from(base);
        self
    }

    pub fn spawn_pin_refresh(&self) {
        if self.config.uses_custom_assets() {
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            loop {
                time::sleep(crate::upstream::REFRESH_INTERVAL).await;
                service.refresh_pins_logged().await;
            }
        });
    }

    fn current_pins(&self) -> Arc<UboPins> {
        Arc::clone(&self.pins.read().unwrap_or_else(PoisonError::into_inner))
    }

    async fn refresh_pins_logged(&self) {
        match self.refresh_pins(pins::fetch(&self.client).await).await {
            Ok(Some(pins)) => {
                let (_, version, checksum) = pins.assets(self.config.use_helium_assets);
                observability::refresh(
                    "ubo_pins",
                    "updated",
                    serde_json::json!({ "version": version, "sha256": checksum }),
                );
            }
            Ok(None) => {}
            Err(err) => {
                observability::refresh("ubo_pins", "failed", serde_json::json!({ "error": err }));
            }
        }
    }

    async fn refresh_pins(
        &self,
        candidate: Result<UboPins, String>,
    ) -> Result<Option<Arc<UboPins>>, String> {
        let candidate = Arc::new(candidate?);
        let current = self.current_pins();
        let flavor = self.config.use_helium_assets;
        if current.assets(flavor) == candidate.assets(flavor) {
            return Ok(None);
        }

        assets::reload_assets(self, &candidate)
            .await
            .map_err(|_| "upstream uBO pins did not produce a valid assets.json".to_string())?;

        *self.pins.write().unwrap_or_else(PoisonError::into_inner) = Arc::clone(&candidate);
        self.ready.store(true, Ordering::Release);

        let (_, _, old_checksum) = current.assets(flavor);
        let (_, _, new_checksum) = candidate.assets(flavor);
        if old_checksum != new_checksum {
            self.cache.remove(&assets::cache_key(old_checksum)).await;
        }
        Ok(Some(candidate))
    }

    pub fn preload_assets(&self) {
        let service = self.clone();
        tokio::spawn(async move {
            for attempt in 1..=3 {
                if service.handle_assets().await.is_ok() {
                    return;
                }
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "event": "readiness",
                        "component": "ubo",
                        "state": "retrying",
                        "attempt": attempt,
                    })
                );
                if attempt < 3 {
                    time::sleep(Duration::from_secs(1)).await;
                }
            }
        });
    }

    pub fn spawn_cache_cleanup(&self) {
        self.cache.spawn_cleanup();
    }

    pub fn spawn_stats_logger(&self) {
        let service = self.clone();
        tokio::spawn(async move {
            let mut previous = 0;
            loop {
                time::sleep(Duration::from_secs(60 * 60)).await;
                let (hits, misses) = service.cache.counts();
                let sum = hits + misses;
                if sum == previous {
                    continue;
                }

                previous = sum;
                let stats = service.cache.stats().await;
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "event": "service_stats",
                        "cache_entries": stats.count,
                        "cache_bytes": stats.size,
                        "cache_hits": hits,
                        "cache_misses": misses,
                        "upstream_failures": crate::observability::upstream_failure_count(),
                        "ubo_ready": service.is_ready(),
                    })
                );
            }
        });
    }

    pub(crate) async fn handle_assets(&self) -> Result<CachedItem, crate::error::ServiceError> {
        self.pins_resolved
            .get_or_init(|| async {
                if !self.config.uses_custom_assets() {
                    self.refresh_pins_logged().await;
                }
            })
            .await;
        let item = assets::handle_assets(self, &self.current_pins()).await?;
        self.ready.store(true, Ordering::Release);
        Ok(item)
    }

    pub(crate) async fn handle_filterlist(
        &self,
        path: String,
    ) -> Result<CachedItem, crate::error::ServiceError> {
        filterlist::handle_filterlist(self, path).await
    }

    #[cfg(test)]
    pub(crate) async fn cache_stats(&self) -> crate::cache::CacheStats {
        self.cache.stats().await
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::{Router, extract::Path, http::StatusCode};
    use serde_json::json;
    use tokio::net::TcpListener;
    use url::Url;

    use super::*;
    use crate::ubo::{assets::to_pretty_json_4, tags::sha256_hex};

    async fn assets_server(manifests: Vec<(&'static str, String)>) -> String {
        let manifests = Arc::new(manifests);
        let route = Router::new().route(
            "/imputnet/uBlock/refs/tags/{version}/assets/assets.json",
            axum::routing::get(move |Path(version): Path<String>| {
                let manifests = Arc::clone(&manifests);
                async move {
                    manifests
                        .iter()
                        .find(|(tag, _)| *tag == version)
                        .map(|(_, body)| (StatusCode::OK, body.clone()))
                        .unwrap_or((StatusCode::NOT_FOUND, String::new()))
                }
            }),
        );
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, route).await.unwrap();
        });
        format!("http://{addr}")
    }

    fn pinned_service(raw_base: &str) -> UboService {
        let service = UboService::new(Arc::new(Config {
            base_url: Url::parse("http://proxy.local/ubo/").unwrap(),
            use_helium_assets: true,
            custom_assets_url: None,
            custom_assets_checksum: None,
        }))
        .with_raw_github_base(raw_base);
        service.pins_resolved.set(()).unwrap();
        service
    }

    fn pins_with_helium(version: &str, checksum: &str) -> UboPins {
        UboPins {
            version_helium: version.to_string(),
            csum_helium: checksum.to_string(),
            ..UboPins::built_in()
        }
    }

    #[tokio::test]
    async fn failed_pin_fetch_keeps_built_in_pins() {
        let service = pinned_service("http://127.0.0.1:9");
        assert!(
            service
                .refresh_pins(Err("offline".to_string()))
                .await
                .is_err()
        );
        assert_eq!(*service.current_pins(), UboPins::built_in());
    }

    fn manifest(list_url: &str) -> String {
        to_pretty_json_4(&json!({
            "assets.json": { "content": "internal", "contentURL": "assets/assets.json" },
            "easylist": { "content": "filters", "contentURL": list_url }
        }))
        .unwrap()
    }

    async fn easylist_key(service: &UboService) -> String {
        let item = service.handle_assets().await.unwrap();
        let mut json = Vec::new();
        std::io::copy(
            &mut brotli::Decompressor::new(item.body.as_ref(), 4096),
            &mut json,
        )
        .unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(&json).unwrap();
        manifest["easylist"]["contentURL"]
            .as_str()
            .unwrap()
            .strip_prefix("http://proxy.local/ubo/")
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn pin_refresh_swaps_only_after_tagged_assets_verify() {
        let first = manifest("https://lists.example/a/easylist.txt");
        let second = manifest("https://lists.example/b/easylist.txt");
        let first_pins = pins_with_helium("9.9.8", &sha256_hex(first.as_bytes()));
        let second_pins = pins_with_helium("9.9.9", &sha256_hex(second.as_bytes()));
        let service = pinned_service(
            &assets_server(vec![
                ("9.9.8", first),
                ("9.9.9", second.clone()),
                ("9.9.10", second),
            ])
            .await,
        );

        let swapped = service.refresh_pins(Ok(first_pins.clone())).await.unwrap();
        assert_eq!(swapped.as_deref(), Some(&first_pins));
        assert!(service.is_ready());
        let first_etag = service.handle_assets().await.unwrap().etag;
        let first_key = easylist_key(&service).await;

        service.refresh_pins(Ok(second_pins.clone())).await.unwrap();
        assert_eq!(*service.current_pins(), second_pins);
        let second_etag = service.handle_assets().await.unwrap().etag;
        let second_key = easylist_key(&service).await;
        assert_ne!(second_etag, first_etag);
        assert_ne!(second_key, first_key);
        assert_eq!(
            service.allowlist.get_urls_for_path(&second_key).await,
            Some(vec!["https://lists.example/b/easylist.txt".to_string()])
        );
        assert_eq!(
            service.allowlist.get_urls_for_path(&first_key).await,
            Some(vec!["https://lists.example/a/easylist.txt".to_string()]),
            "routes from a superseded manifest must stay valid for clients that cached it"
        );
        assert_eq!(service.cache_stats().await.count, 1);

        let missing_tag_cached_checksum = UboPins {
            version_helium: "9.9.12".to_string(),
            ..second_pins.clone()
        };
        assert!(
            service
                .refresh_pins(Ok(missing_tag_cached_checksum))
                .await
                .is_err()
        );

        let vanilla_only = UboPins {
            version_vanilla: "9.9.9".to_string(),
            ..second_pins.clone()
        };
        assert!(
            service
                .refresh_pins(Ok(vanilla_only))
                .await
                .unwrap()
                .is_none()
        );

        let bad_checksum = pins_with_helium("9.9.10", &"0".repeat(64));
        assert!(service.refresh_pins(Ok(bad_checksum)).await.is_err());
        let missing_tag = pins_with_helium("9.9.11", &"0".repeat(64));
        assert!(service.refresh_pins(Ok(missing_tag)).await.is_err());
        assert_eq!(*service.current_pins(), second_pins);
        assert_eq!(service.handle_assets().await.unwrap().etag, second_etag);

        service.refresh_pins(Ok(first_pins.clone())).await.unwrap();
        assert_eq!(service.handle_assets().await.unwrap().etag, first_etag);
        assert_eq!(easylist_key(&service).await, first_key);
        assert_eq!(
            service.allowlist.get_urls_for_path(&first_key).await,
            Some(vec!["https://lists.example/a/easylist.txt".to_string()])
        );
    }
}
