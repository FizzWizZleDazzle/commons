use anyhow::{Context, bail};
use pgvector::Vector;
use serde::Deserialize;
use serde_json::json;

/// Client for any server that speaks the OpenAI `/v1/embeddings` API.
/// Hugging Face text-embeddings-inference, Ollama, vLLM and OpenAI all do.
#[derive(Clone)]
pub struct Embedder {
    http: reqwest::Client,
    url: String,
    model: String,
    api_key: Option<String>,
    dim: usize,
    max_chars: usize,
}

#[derive(Deserialize)]
struct Response {
    data: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    embedding: Vec<f32>,
}

impl Embedder {
    pub fn new(
        base_url: &str,
        model: String,
        api_key: Option<String>,
        dim: usize,
        max_chars: usize,
    ) -> Self {
        let url = format!("{}/v1/embeddings", base_url.trim_end_matches('/'));
        Self {
            http: reqwest::Client::new(),
            url,
            model,
            api_key,
            dim,
            max_chars,
        }
    }

    /// Embeds `text`. Text longer than the configured limit is cut, since
    /// most local models reject input past their context window.
    pub async fn embed(&self, text: &str) -> anyhow::Result<Vector> {
        let text = match text.char_indices().nth(self.max_chars) {
            Some((i, _)) => &text[..i],
            None => text,
        };
        let mut req = self
            .http
            .post(&self.url)
            .json(&json!({ "model": self.model, "input": [text] }));
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.context("calling embedding server")?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("embedding server returned {status}: {body}");
        }
        let mut parsed: Response = resp.json().await.context("parsing embedding response")?;
        let Some(item) = parsed.data.pop() else {
            bail!("embedding server returned no vectors");
        };
        if item.embedding.len() != self.dim {
            bail!(
                "embedding server returned {} dimensions, expected {}",
                item.embedding.len(),
                self.dim
            );
        }
        Ok(Vector::from(item.embedding))
    }
}
