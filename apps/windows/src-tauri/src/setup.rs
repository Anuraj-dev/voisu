//! Key setup: decide, per provider, whether a pasted key is new, kept or
//! missing; check new keys against the provider; and save only when every
//! key passes. The provider round trip is injected so the decision logic is
//! tested without a network.

use std::future::Future;

use serde::Serialize;
use voisu_core::{
    Credential, INSTANT_KEY_PROMPT, NarilabsFailure, Provider, ProviderKeyStatus, SecretStore,
};

use crate::settings::CloudModel;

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
    // Instant's copy is shared with Linux.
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

/// The keys a cloud model dictates with.
pub fn required_providers(model: CloudModel) -> &'static [Provider] {
    match model {
        CloudModel::Accurate => &[Provider::Groq, Provider::Deepgram],
        CloudModel::Instant => &[Provider::Narilabs],
    }
}

/// Whether every key `model` needs is stored.
pub fn keys_ready(model: CloudModel, mut has_key: impl FnMut(Provider) -> bool) -> bool {
    required_providers(model)
        .iter()
        .all(|provider| has_key(*provider))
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
    /// Setup's chosen model's keys. Empty on the API keys page, where only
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
    /// Every involved provider passed, so the chosen model can dictate.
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

/// Why the cloud model did not change, for the window to show beside the
/// chips. `reason` is `needsKey`, `rejected`, `no_credits`, `unreachable`,
/// `needsKeys` or `save`.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ModelRefusal {
    pub reason: &'static str,
    pub message: String,
}

impl ModelRefusal {
    pub fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

pub const KEY_STORE: &str = if cfg!(target_os = "macos") {
    "The macOS Keychain"
} else {
    "Windows Credential Manager"
};

/// Instant's gate: the `pasted` key, else the stored one, must pass a live
/// check before `commit` switches the model. A pasted key is stored only once
/// it passes. Any refusal returns before `commit`, so the model is unchanged.
pub async fn use_instant<F>(
    store: &mut impl SecretStore,
    pasted: Option<String>,
    check: impl FnOnce(Credential) -> F,
    commit: impl FnOnce() -> Result<(), String>,
) -> Result<(), ModelRefusal>
where
    F: Future<Output = ProviderKeyStatus>,
{
    let pasted = pasted.filter(|key| !key.trim().is_empty());
    let is_new = pasted.is_some();
    let credential = match pasted {
        Some(key) => Credential::new(key.trim().to_owned())
            .map_err(|_| ModelRefusal::new("rejected", "That doesn't look like a key."))?,
        None => store
            .load(Provider::Narilabs)
            .map_err(|_| ModelRefusal::new("needsKey", INSTANT_KEY_PROMPT))?,
    };
    let status = check(credential.clone()).await;
    tracing::info!(?status, "Nari Labs key check");
    if let Some(failure) = NarilabsFailure::from_key_status(status) {
        let reason = match failure {
            NarilabsFailure::Rejected => "rejected",
            NarilabsFailure::NoCredits => "no_credits",
            NarilabsFailure::Unreachable => "unreachable",
        };
        return Err(ModelRefusal::new(reason, failure.key_check_message()));
    }
    if is_new {
        store
            .replace(Provider::Narilabs, credential)
            .map_err(|error| {
                tracing::error!(diagnostic = error.diagnostic(), "Nari Labs key save failed");
                ModelRefusal::new(
                    "save",
                    format!("{KEY_STORE} refused to save the Nari Labs key."),
                )
            })?;
    }
    commit().map_err(|message| ModelRefusal::new("save", message))
}

/// Whether the setup window opens at launch: always on a manual launch, and
/// on a login launch only when keys are missing.
pub fn should_open_window(launched_at_login: bool, keys_ready: bool) -> bool {
    !launched_at_login || !keys_ready
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use voisu_core::{BoundaryError, BoundaryKind};

    fn key(pasted: Option<&str>, saved: bool) -> KeyInput {
        KeyInput {
            pasted: pasted.map(str::to_owned),
            saved,
        }
    }

    /// Setup's two-key (Accurate) form.
    fn inputs(groq: Option<&str>, deepgram: Option<&str>, saved: (bool, bool)) -> KeyInputs {
        KeyInputs {
            groq: key(groq, saved.0),
            deepgram: key(deepgram, saved.1),
            narilabs: KeyInput::default(),
            required: required_providers(CloudModel::Accurate),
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
        // Instant user with no Groq or Deepgram key replaces the Nari key.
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
    fn nari_key_check_uses_the_shared_instant_copy() {
        let refused = status_result(Provider::Narilabs, ProviderKeyStatus::QuotaExhausted);
        assert_eq!(refused.state, KeyState::Invalid);
        assert_eq!(
            refused.message,
            NarilabsFailure::NoCredits.key_check_message()
        );
        assert!(status_result(Provider::Narilabs, ProviderKeyStatus::Valid).passes());
    }

    #[test]
    fn each_cloud_model_is_ready_with_only_its_own_keys() {
        let has = |stored: &'static [Provider]| move |p: Provider| stored.contains(&p);
        let both = &[Provider::Groq, Provider::Deepgram];
        let nari = &[Provider::Narilabs];
        assert!(keys_ready(CloudModel::Accurate, has(both)));
        assert!(!keys_ready(CloudModel::Accurate, has(&[Provider::Groq])));
        assert!(!keys_ready(CloudModel::Accurate, has(nari)));
        assert!(keys_ready(CloudModel::Instant, has(nari)));
        assert!(!keys_ready(CloudModel::Instant, has(both)));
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

    /// A Nari key store holding `stored`, recording what is written.
    #[derive(Default)]
    struct FakeStore {
        stored: Option<&'static str>,
        refuse_writes: bool,
        written: Vec<String>,
    }

    impl SecretStore for FakeStore {
        fn replace(&mut self, _: Provider, credential: Credential) -> Result<(), BoundaryError> {
            if self.refuse_writes {
                return Err(BoundaryError::new(BoundaryKind::SecretStorage, "refused"));
            }
            self.written
                .push(credential.expose_to_boundary().to_owned());
            Ok(())
        }

        fn load(&mut self, _: Provider) -> Result<Credential, BoundaryError> {
            let key = self
                .stored
                .ok_or_else(|| BoundaryError::new(BoundaryKind::SecretStorage, "absent"))?;
            Ok(Credential::new(key.to_owned()).unwrap())
        }
    }

    /// Runs the Instant gate with a checker answering `status`; returns the
    /// refusal reason (if any) and whether the model was committed.
    async fn gate(
        store: &mut FakeStore,
        pasted: Option<&str>,
        status: ProviderKeyStatus,
    ) -> (Option<&'static str>, bool) {
        let mut committed = false;
        let result = use_instant(
            store,
            pasted.map(str::to_owned),
            |_| std::future::ready(status),
            || {
                committed = true;
                Ok(())
            },
        )
        .await;
        (result.err().map(|refusal| refusal.reason), committed)
    }

    #[tokio::test]
    async fn instant_never_commits_without_a_passing_check() {
        let failures = [
            (ProviderKeyStatus::InvalidKey, "rejected"),
            (ProviderKeyStatus::QuotaExhausted, "no_credits"),
            (ProviderKeyStatus::RateLimited, "unreachable"),
            (ProviderKeyStatus::Unreachable, "unreachable"),
        ];
        for (status, reason) in failures {
            for pasted in [Some("nl_new"), None] {
                let mut store = FakeStore {
                    stored: Some("nl_saved"),
                    ..FakeStore::default()
                };
                let outcome = gate(&mut store, pasted, status).await;
                assert_eq!(outcome, (Some(reason), false), "{status:?} {pasted:?}");
                assert!(store.written.is_empty(), "a failing key is never stored");
            }
        }
    }

    #[tokio::test]
    async fn instant_without_any_key_asks_for_one() {
        let mut store = FakeStore::default();
        let outcome = gate(&mut store, Some("  "), ProviderKeyStatus::Valid).await;
        assert_eq!(outcome, (Some("needsKey"), false));
    }

    #[tokio::test]
    async fn instant_does_not_commit_when_the_pasted_key_cannot_be_stored() {
        let mut store = FakeStore {
            refuse_writes: true,
            ..FakeStore::default()
        };
        let outcome = gate(&mut store, Some("nl_new"), ProviderKeyStatus::Valid).await;
        assert_eq!(outcome, (Some("save"), false));
    }

    #[tokio::test]
    async fn instant_commits_a_passing_key_and_stores_only_a_pasted_one() {
        let mut store = FakeStore {
            stored: Some("nl_saved"),
            ..FakeStore::default()
        };
        assert_eq!(
            gate(&mut store, None, ProviderKeyStatus::Valid).await,
            (None, true)
        );
        assert!(store.written.is_empty());
        let outcome = gate(&mut store, Some(" nl_new "), ProviderKeyStatus::Valid).await;
        assert_eq!(outcome, (None, true));
        assert_eq!(store.written, ["nl_new"]);
    }

    #[test]
    fn key_state_serializes_for_the_ui_contract() {
        let json = serde_json::to_string(&KeyResult::new(KeyState::Kept, "x")).unwrap();
        assert_eq!(json, r#"{"state":"kept","message":"x"}"#);
    }
}
