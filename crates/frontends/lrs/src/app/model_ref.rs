//! Model refs are `provider:model` or `provider/model`, and the TUI needs the
//! provider apart from the model to group pickers and to name a missing key.

use protocol::Provider;

/// Split a model ref into its provider and the provider's own model id.
///
/// Two spellings name a provider. The engine's is `prefix:model`. The in-process
/// gateway's is `provider/model`, which counts only for a provider that is
/// connected: without a key `openai/gpt-4o` is just an OpenRouter id, which is
/// how the gateway routes it. Anything else belongs to openrouter, whose refs are
/// bare `vendor/model` ids.
pub fn split_ref<'a>(ref_: &'a str, providers: &[Provider]) -> (String, &'a str) {
    if let Some((prov, mid)) = ref_.split_once(':')
        && providers.iter().any(|p| p.name == prov)
    {
        return (prov.to_string(), mid);
    }
    if let Some((prov, mid)) = ref_.split_once('/')
        && prov != "openrouter"
        && providers.iter().any(|p| p.name == prov && p.connected)
    {
        return (prov.to_string(), mid);
    }
    ("openrouter".to_string(), ref_)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ref_without_a_known_prefix_belongs_to_openrouter() {
        let provs = vec![
            Provider { name: "anthropic".into(), api_key_env: String::new(), base_url: String::new(), connected: false, models: vec![] },
            Provider { name: "opencode-go".into(), api_key_env: String::new(), base_url: String::new(), connected: false, models: vec![] },
        ];
        assert_eq!(split_ref("anthropic:claude-opus-5", &provs), ("anthropic".into(), "claude-opus-5"));
        // openrouter refs are bare and full of slashes; the ':' rule must not fire
        assert_eq!(split_ref("z-ai/glm-4.6", &provs), ("openrouter".into(), "z-ai/glm-4.6"));
        // a prefix that isn't a configured provider is part of the model id
        assert_eq!(split_ref("weird:thing", &provs), ("openrouter".into(), "weird:thing"));
    }

    #[test]
    fn a_slash_ref_belongs_to_its_provider_only_while_that_provider_is_connected() {
        let provs = vec![
            Provider { name: "llamacpp".into(), connected: true, api_key_env: String::new(), base_url: String::new(), models: vec![] },
            Provider { name: "openai".into(), connected: false, api_key_env: String::new(), base_url: String::new(), models: vec![] },
        ];
        assert_eq!(
            split_ref("llamacpp/inkling/Inkling-2-Mini-UD-Q4_K_M.gguf", &provs),
            ("llamacpp".into(), "inkling/Inkling-2-Mini-UD-Q4_K_M.gguf"),
        );
        // No key for openai, so this is the OpenRouter id it has always been.
        assert_eq!(split_ref("openai/gpt-4o", &provs), ("openrouter".into(), "openai/gpt-4o"));
        let keyed = vec![Provider { name: "openai".into(), connected: true, api_key_env: String::new(), base_url: String::new(), models: vec![] }];
        assert_eq!(split_ref("openai/gpt-4o", &keyed), ("openai".into(), "gpt-4o"));
    }
}
