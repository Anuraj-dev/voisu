//! Key setup: decide, per provider, whether a pasted key is new, kept or
//! missing; check new keys against the provider; and save only when every
//! key passes. The provider round trip is injected so the decision logic is
//! tested without a network.

use std::future::Future;

use serde::Serialize;
use voisu_core::{Credential, NarilabsFailure, Provider, ProviderKeyStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyState {
    Valid,
    Invalid,
    Kept,
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeyResult {
    pub state: KeyState,
    pub message: String,
}

impl KeyResult {
    fn new(state: KeyState, message: impl Into<String>) -> Self {
        Self {
            state,
            message: message.into(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(KeyState::Invalid, message)
    }

    pub fn passes(&self) -> bool {
        matches!(self.state, KeyState::Valid | KeyState::Kept)
    }
}

pub fn provider_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Groq => "Groq",
        Provider::Deepgram => "Deepgram",
        Provider::Narilabs => "Nari Labs",
    }
}

/// The user-facing reason for a provider's verdict. The Linux headline
/// points at `voisu setup`, which does not exist here.
pub fn status_result(provider: Provider, status: ProviderKeyStatus) -> KeyResult {
    // Nari Labs copy is shared with Linux.
    if provider == Provider::Narilabs {
        return match NarilabsFailure::from_key_status(status) {
            None => KeyResult::new(KeyState::Valid, "Nari Labs accepted this key."),
            Some(failure) => KeyResult::new(KeyState::Invalid, failure.key_check_message()),
        };
    }
    let name = provider_name(provider);
    match status {
        ProviderKeyStatus::Valid => {
            KeyResult::new(KeyState::Valid, format!("{name} accepted this key."))
        }
        ProviderKeyStatus::InvalidKey => KeyResult::new(
            KeyState::Invalid,
            format!("{name} rejected this key. Check that you copied all of it."),
        ),
        ProviderKeyStatus::RateLimited => KeyResult::new(
            KeyState::Invalid,
            format!("{name} is rate-limiting this key right now. Try again in a minute."),
        ),
        ProviderKeyStatus::QuotaExhausted => KeyResult::new(
            KeyState::Invalid,
            format!("{name} says this key's quota is used up."),
        ),
        ProviderKeyStatus::Unreachable => KeyResult::new(
            KeyState::Invalid,
            format!("Couldn't reach {name}. Check your internet connection and try again."),
        ),
    }
}

/// The keys Setup asks for; a Nari Labs key is optional there.
pub const REQUIRED: &[Provider] = &[Provider::Groq, Provider::Deepgram];

/// Whether the stored keys can dictate: Groq and Deepgram, or a Nari Labs key.
pub fn keys_ready(mut has_key: impl FnMut(Provider) -> bool) -> bool {
    has_key(Provider::Narilabs) || REQUIRED.iter().all(|provider| has_key(*provider))
}

enum Input {
    New(Credential),
    Settled(KeyResult),
}

fn classify(provider: Provider, pasted: Option<String>, saved: bool) -> Input {
    let name = provider_name(provider);
    let trimmed = pasted.as_deref().map(str::trim).unwrap_or_default();
    if trimmed.is_empty() {
        return Input::Settled(if saved {
            KeyResult::new(KeyState::Kept, "Keeping your saved key.")
        } else {
            KeyResult::new(KeyState::Missing, format!("Paste a {name} key."))
        });
    }
    match Credential::new(trimmed.to_owned()) {
        Ok(credential) => Input::New(credential),
        Err(_) => Input::Settled(KeyResult::new(
            KeyState::Invalid,
            "That doesn't look like a key.",
        )),
    }
}

/// One provider's field: what the user pasted (`None` or blank means
/// "leave as is") and whether a key is already stored.
#[derive(Default)]
pub struct KeyInput {
    pub pasted: Option<String>,
    pub saved: bool,
}

impl KeyInput {
    fn pasted(&self) -> bool {
        self.pasted
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
    }
}

pub struct KeyInputs {
    pub groq: KeyInput,
    pub deepgram: KeyInput,
    pub narilabs: KeyInput,
    /// Providers that must end up with a passing key, pasted or kept:
    /// [`REQUIRED`] in Setup. Empty on the API keys page, where only
    /// the pasted key counts.
    pub required: &'static [Provider],
}

pub struct Evaluation {
    /// One result per provider involved (required or pasted); `None` for a
    /// provider this save did not touch.
    pub groq: Option<KeyResult>,
    pub deepgram: Option<KeyResult>,
    pub narilabs: Option<KeyResult>,
    /// Keys to store. Empty unless every involved provider passed and at
    /// least one key is new: a partial save would leave a half-working
    /// setup.
    pub to_store: Vec<(Provider, Credential)>,
}

impl Evaluation {
    /// Every involved provider passed, so they can be stored.
    pub fn all_pass(&self) -> bool {
        [&self.groq, &self.deepgram, &self.narilabs]
            .into_iter()
            .flatten()
            .all(KeyResult::passes)
    }
}

pub async fn evaluate<C, F>(inputs: KeyInputs, check: C) -> Evaluation
where
    C: Fn(Provider, Credential) -> F,
    F: Future<Output = ProviderKeyStatus>,
{
    let required = inputs.required;
    let involved =
        |provider: Provider, input: &KeyInput| required.contains(&provider) || input.pasted();
    let input = |provider: Provider, input: KeyInput| {
        involved(provider, &input).then(|| classify(provider, input.pasted, input.saved))
    };
    let groq = input(Provider::Groq, inputs.groq);
    let deepgram = input(Provider::Deepgram, inputs.deepgram);
    let narilabs = input(Provider::Narilabs, inputs.narilabs);

    let run = |provider: Provider, input: Option<Input>| {
        let check = &check;
        async move {
            match input? {
                Input::New(credential) => {
                    let status = check(provider, credential.clone()).await;
                    Some((status_result(provider, status), Some(credential)))
                }
                Input::Settled(result) => Some((result, None)),
            }
        }
    };
    let (groq, deepgram, narilabs) = tokio::join!(
        run(Provider::Groq, groq),
        run(Provider::Deepgram, deepgram),
        run(Provider::Narilabs, narilabs)
    );
    let (groq, groq_new) = groq.unzip();
    let (deepgram, deepgram_new) = deepgram.unzip();
    let (narilabs, narilabs_new) = narilabs.unzip();

    let mut evaluation = Evaluation {
        groq,
        deepgram,
        narilabs,
        to_store: Vec::new(),
    };
    if evaluation.all_pass() {
        evaluation.to_store = [
            (Provider::Groq, groq_new.flatten()),
            (Provider::Deepgram, deepgram_new.flatten()),
            (Provider::Narilabs, narilabs_new.flatten()),
        ]
        .into_iter()
        .filter_map(|(provider, credential)| credential.map(|c| (provider, c)))
        .collect();
    }
    evaluation
}

pub const KEY_STORE: &str = if cfg!(target_os = "macos") {
    "The macOS Keychain"
} else {
    "Windows Credential Manager"
};

/// Whether the setup window opens at launch: always on a manual launch, and
/// on a login launch only when keys are missing.
pub fn should_open_window(launched_at_login: bool, keys_ready: bool) -> bool {
    !launched_at_login || !keys_ready
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn key(pasted: Option<&str>, saved: bool) -> KeyInput {
        KeyInput {
            pasted: pasted.map(str::to_owned),
            saved,
        }
    }

    /// Setup's form without the optional Nari Labs key.
    fn inputs(groq: Option<&str>, deepgram: Option<&str>, saved: (bool, bool)) -> KeyInputs {
        KeyInputs {
            groq: key(groq, saved.0),
            deepgram: key(deepgram, saved.1),
            narilabs: KeyInput::default(),
            required: REQUIRED,
        }
    }

    fn state(result: &Option<KeyResult>) -> KeyState {
        result.as_ref().expect("provider involved").state
    }

    /// A checker that accepts only `good-*` keys and records what it saw.
    fn checker(
        seen: &Mutex<Vec<(Provider, String)>>,
    ) -> impl Fn(Provider, Credential) -> std::future::Ready<ProviderKeyStatus> + '_ {
        move |provider, credential| {
            let key = credential.expose_to_boundary().to_owned();
            let status = if key.starts_with("good-") {
                ProviderKeyStatus::Valid
            } else {
                ProviderKeyStatus::InvalidKey
            };
            seen.lock().unwrap().push((provider, key));
            std::future::ready(status)
        }
    }

    fn stored(evaluation: &Evaluation) -> Vec<(Provider, String)> {
        evaluation
            .to_store
            .iter()
            .map(|(p, c)| (*p, c.expose_to_boundary().to_owned()))
            .collect()
    }

    #[tokio::test]
    async fn first_setup_saves_both_trimmed_keys_when_both_pass() {
        let seen = Mutex::new(Vec::new());
        let evaluation = evaluate(
            inputs(Some("  good-g \n"), Some("good-d"), (false, false)),
            checker(&seen),
        )
        .await;
        assert_eq!(state(&evaluation.groq), KeyState::Valid);
        assert_eq!(state(&evaluation.deepgram), KeyState::Valid);
        assert_eq!(
            stored(&evaluation),
            vec![
                (Provider::Groq, "good-g".to_owned()),
                (Provider::Deepgram, "good-d".to_owned())
            ]
        );
    }

    #[tokio::test]
    async fn one_rejected_key_saves_nothing() {
        let seen = Mutex::new(Vec::new());
        let evaluation = evaluate(
            inputs(Some("good-g"), Some("bad-d"), (false, false)),
            checker(&seen),
        )
        .await;
        assert_eq!(state(&evaluation.groq), KeyState::Valid);
        assert_eq!(state(&evaluation.deepgram), KeyState::Invalid);
        assert!(
            evaluation
                .deepgram
                .as_ref()
                .unwrap()
                .message
                .contains("Deepgram rejected")
        );
        assert!(evaluation.to_store.is_empty());
    }

    #[tokio::test]
    async fn a_missing_key_on_first_setup_saves_nothing_but_the_pasted_one_is_checked() {
        let seen = Mutex::new(Vec::new());
        let evaluation =
            evaluate(inputs(Some("good-g"), None, (false, false)), checker(&seen)).await;
        assert_eq!(state(&evaluation.deepgram), KeyState::Missing);
        assert!(evaluation.to_store.is_empty());
        // The pasted Groq key is still checked so its result is shown.
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn blank_field_keeps_a_saved_key_and_replaces_only_the_new_one() {
        let seen = Mutex::new(Vec::new());
        let evaluation = evaluate(
            inputs(Some("good-g2"), Some("   "), (true, true)),
            checker(&seen),
        )
        .await;
        assert_eq!(state(&evaluation.deepgram), KeyState::Kept);
        assert_eq!(
            stored(&evaluation),
            vec![(Provider::Groq, "good-g2".to_owned())]
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "a kept key is not re-checked"
        );
    }

    #[tokio::test]
    async fn nothing_new_stores_nothing() {
        let seen = Mutex::new(Vec::new());
        let evaluation = evaluate(inputs(None, None, (true, true)), checker(&seen)).await;
        assert!(evaluation.to_store.is_empty());
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_key_with_an_inner_line_break_is_rejected_without_a_request() {
        let seen = Mutex::new(Vec::new());
        let evaluation = evaluate(
            inputs(Some("good-g\nextra"), Some("good-d"), (false, false)),
            checker(&seen),
        )
        .await;
        assert_eq!(state(&evaluation.groq), KeyState::Invalid);
        assert!(evaluation.to_store.is_empty());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn api_keys_page_saves_one_pasted_key_and_leaves_the_others_alone() {
        let seen = Mutex::new(Vec::new());
        let evaluation = evaluate(
            KeyInputs {
                groq: KeyInput::default(),
                deepgram: KeyInput::default(),
                narilabs: key(Some("good-n2"), true),
                required: &[],
            },
            checker(&seen),
        )
        .await;
        assert_eq!(evaluation.groq, None);
        assert_eq!(evaluation.deepgram, None);
        assert_eq!(
            stored(&evaluation),
            vec![(Provider::Narilabs, "good-n2".to_owned())]
        );
    }

    #[test]
    fn nari_key_check_uses_the_shared_copy() {
        let refused = status_result(Provider::Narilabs, ProviderKeyStatus::QuotaExhausted);
        assert_eq!(refused.state, KeyState::Invalid);
        assert_eq!(
            refused.message,
            NarilabsFailure::NoCredits.key_check_message()
        );
        assert!(status_result(Provider::Narilabs, ProviderKeyStatus::Valid).passes());
    }

    #[test]
    fn ready_with_groq_and_deepgram_or_a_nari_labs_key() {
        let has = |stored: &'static [Provider]| move |p: Provider| stored.contains(&p);
        assert!(keys_ready(has(&[Provider::Groq, Provider::Deepgram])));
        assert!(keys_ready(has(&[Provider::Narilabs])));
        assert!(!keys_ready(has(&[Provider::Groq])));
        assert!(!keys_ready(has(&[Provider::Deepgram])));
    }

    /// Setup's Nari Labs field is optional, but a refused key there still
    /// saves nothing, so the user sees why.
    #[tokio::test]
    async fn setup_checks_a_pasted_nari_key_and_does_not_need_one() {
        for (pasted, stores) in [(None, 2), (Some("good-n"), 3), (Some("bad-n"), 0)] {
            let seen = Mutex::new(Vec::new());
            let evaluation = evaluate(
                KeyInputs {
                    narilabs: key(pasted, false),
                    ..inputs(Some("good-g"), Some("good-d"), (false, false))
                },
                checker(&seen),
            )
            .await;
            assert_eq!(evaluation.to_store.len(), stores, "{pasted:?}");
        }
    }

    #[test]
    fn every_failing_status_is_invalid_and_names_the_provider() {
        for status in [
            ProviderKeyStatus::InvalidKey,
            ProviderKeyStatus::RateLimited,
            ProviderKeyStatus::QuotaExhausted,
            ProviderKeyStatus::Unreachable,
        ] {
            let result = status_result(Provider::Groq, status);
            assert_eq!(result.state, KeyState::Invalid);
            assert!(result.message.contains("Groq"), "{}", result.message);
            assert!(!result.message.contains("voisu setup"));
        }
    }

    #[test]
    fn window_opens_on_manual_launch_or_when_keys_are_missing() {
        assert!(should_open_window(false, true));
        assert!(should_open_window(false, false));
        assert!(should_open_window(true, false));
        assert!(!should_open_window(true, true));
    }

    #[test]
    fn key_state_serializes_for_the_ui_contract() {
        let json = serde_json::to_string(&KeyResult::new(KeyState::Kept, "x")).unwrap();
        assert_eq!(json, r#"{"state":"kept","message":"x"}"#);
    }
}
