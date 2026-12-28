//! The list of OpenAI-compatible providers, written as Markdown from `config/providers.toml`.
//! `guide/reference/openai-compatible-providers.md` is this function's output; a test fails when
//! the two differ.

use crate::registry::builtin_compat_specs;

/// The OpenAI-compatible providers as Markdown.
pub fn compatible_providers_markdown() -> String {
    let specs = builtin_compat_specs();
    let mut out = format!(
        "# OpenAI-compatible providers\n\n\
         <!-- Written by `LV_UPDATE_REFERENCE=1 cargo test -p lv-providers --test reference` from the code; do not edit. -->\n\n\
         These {} providers serve OpenAI's API, so one adapter serves them all. Each is an entry in\n\
         `config/providers.toml`, built into the gateway. Any other server with OpenAI's API works as\n\
         `provider: openai` with its `api_base`. A deployment names a provider by its id:\n\n\
         ```yaml\n\
         model_groups:\n  \
           - name: llama\n    \
             deployments:\n      \
               - {{provider: groq, model: llama-3.3-70b-versatile, api_key: \"${{env:GROQ_API_KEY}}\"}}\n\
         ```\n\n\
         Without `api_key`, the key is read from the variable in the *Key* column. A provider with no\n\
         address needs `api_base` on every deployment; one whose address holds `${{NAME}}` takes `NAME` from\n\
         `credentials` (in lower case) or the environment. None of these has been checked against its\n\
         real API yet: each is tested against the shared OpenAI tests and its request addresses.\n\n\
         | Id | Provider | Address | Key | Embeddings | Rerank |\n\
         |---|---|---|---|---|---|\n",
        specs.len()
    );
    for (id, spec) in &specs {
        let address = match &spec.base_url {
            Some(url) => format!("`{url}`"),
            None => "`api_base` on the deployment".into(),
        };
        let key = match (&spec.api_key_env, spec.auth_required) {
            (_, false) => "none needed".to_string(),
            (Some(var), true) => format!("`{var}`"),
            (None, true) => "`api_key` on the deployment".into(),
        };
        let rerank = match &spec.rerank {
            Some(style) => match &spec.rerank_path {
                Some(path) => format!("yes, {style}'s shape, at `{path}`"),
                None => format!("yes, {style}'s shape"),
            },
            None => "no".into(),
        };
        out.push_str(&format!(
            "| `{id}` | {} | {address} | {key} | {} | {rerank} |\n",
            spec.display_name.as_deref().unwrap_or(id),
            if spec.embeddings { "yes" } else { "no" },
        ));
    }
    out
}
