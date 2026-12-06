use crate::config::http_url;
use anyhow::{Result, ensure};
use futures_util::StreamExt;
use std::{
    collections::HashMap,
    future::Future,
    hash::Hash,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;

type Outcome = std::result::Result<(), String>;

pub struct Job(watch::Receiver<Option<Outcome>>);

impl Job {
    pub async fn wait(mut self) -> Outcome {
        match self.0.wait_for(Option::is_some).await {
            Ok(value) => value.as_ref().expect("completed refresh").clone(),
            Err(_) => Err("下载任务已中断".into()),
        }
    }
}

struct JobState<K> {
    pending: HashMap<K, watch::Receiver<Option<Outcome>>>,
    results: HashMap<K, Outcome>,
}

pub struct Jobs<K>(Arc<Mutex<JobState<K>>>);

impl<K> Default for Jobs<K> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(JobState {
            pending: HashMap::new(),
            results: HashMap::new(),
        })))
    }
}

impl<K: Eq + Hash + Clone + Send + 'static> Jobs<K> {
    pub fn result(&self, key: &K) -> Option<Outcome> {
        self.0.lock().unwrap().results.get(key).cloned()
    }

    pub fn retain(&self, keep: impl FnMut(&K) -> bool) {
        let mut keep = keep;
        self.0.lock().unwrap().results.retain(|key, _| keep(key));
    }

    pub fn start(&self, key: K, work: impl Future<Output = Result<()>> + Send + 'static) -> Job {
        let mut state = self.0.lock().unwrap();
        if let Some(job) = state.pending.get(&key) {
            return Job(job.clone());
        }

        let (sender, receiver) = watch::channel(None);
        state.pending.insert(key.clone(), receiver.clone());
        let jobs = self.0.clone();
        // The download lives independently of the HTTP request that started it.
        tokio::spawn(async move {
            let outcome = tokio::spawn(work)
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()));
            let mut state = jobs.lock().unwrap();
            state.results.insert(key.clone(), outcome.clone());
            sender.send_replace(Some(outcome));
            state.pending.remove(&key);
        });
        Job(receiver)
    }
}

pub async fn download(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    limit: usize,
) -> Result<Vec<u8>> {
    ensure!(http_url(url), "无效的 HTTP 图片或节目单地址");
    let response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        response.status().is_success(),
        "远程服务器返回 HTTP {}",
        response.status().as_u16()
    );
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(reqwest::Error::without_url)?;
        ensure!(
            body.len() + chunk.len() <= limit,
            "下载内容超过 {} MiB",
            limit >> 20
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
