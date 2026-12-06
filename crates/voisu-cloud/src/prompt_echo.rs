// Strips a provider's read-back of its own session prompt from a transcript.
//
// Given silence or noise, Nari Labs' `qwen3-asr` returns its session prompt as
// the transcript: the dictionary glossary ("Anuraj-dev, qwen, grok, ...") and
// any hint sentence after it, verbatim. That can happen for any item, also in
// the middle of a long Recording, so each completed item is filtered on its
// own.
//
// Matching ignores case, punctuation and whitespace. An echo is a run of
// prompt terms that follow each other in the item with nothing but
// punctuation between them, in prompt order (terms may be skipped). To avoid
// deleting spoken lists inside real sentences (e.g. "Compare Claude Code,
// Codex, OpenAI, Anthropic, GPT today."), a run is dropped only when one of
// three conditions holds:
// - it is the entire item and matches every term of a multi-term glossary;
// - it reaches `ECHO_MIN_WEIGHT` and is isolated as its own block (both sides
//   are either an item edge or separated from neighboring words by a sentence
//   boundary: `.`, `!`, `?`, or `\n`); or
// - it is a long read-back: at least `ECHO_MIN_WEIGHT` terms matching the
//   entire glossary, or at least `ECHO_LONG_MIN_WEIGHT` terms covering more than
//   half the glossary, which is far longer than any spoken list even without a
//   sentence boundary before or after it.

/// A run of at least this many dictionary terms is an echo when isolated at
/// item edges or sentence boundaries. Real speech that names a short list
/// inside a sentence stays.
const ECHO_MIN_WEIGHT: usize = 5;

/// A run at least this heavy that also covers most of the glossary is an echo
/// even when adjacent speech has no sentence boundary between them.
const ECHO_LONG_MIN_WEIGHT: usize = 2 * ECHO_MIN_WEIGHT;

/// What the item is checked against, built once per Recording.
#[derive(Default)]
pub(super) struct PromptEcho {
    /// In prompt order: the glossary terms, then each hint sentence.
    terms: Vec<EchoTerm>,
    /// How many of `terms` are glossary terms.
    glossary_terms: usize,
}

struct EchoTerm {
    /// Lowercased letters and digits only.
    normalized: String,
    /// A glossary term counts 1; a hint sentence is an echo on its own.
    weight: usize,
}

/// A maximal run of letters and digits in the item, with its byte span.
struct Token {
    start: usize,
    end: usize,
    normalized: String,
}

fn has_sentence_boundary(gap: &str) -> bool {
    gap.chars().any(|c| matches!(c, '.' | '!' | '?' | '\n'))
}

fn normalize(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn tokens(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut current: Option<Token> = None;
    for (index, c) in text.char_indices() {
        if c.is_alphanumeric() {
            let char_end = index + c.len_utf8();
            let token = current.get_or_insert_with(|| Token {
                start: index,
                end: char_end,
                normalized: String::new(),
            });
            token.end = char_end;
            token.normalized.extend(c.to_lowercase());
        } else if let Some(token) = current.take() {
            tokens.push(token);
        }
    }
    tokens.extend(current);
    tokens
}

impl PromptEcho {
    /// `glossary` is the comma-separated dictionary prompt; `sentences` are
    /// the hint sentences that follow it, each also matched alone.
    pub(super) fn new(glossary: &str, sentences: &[&str]) -> Self {
        let mut terms: Vec<EchoTerm> = glossary
            .split(',')
            .map(normalize)
            .filter(|normalized| !normalized.is_empty())
            .map(|normalized| EchoTerm {
                normalized,
                weight: 1,
            })
            .collect();
        let glossary_terms = terms.len();
        terms.extend(
            sentences
                .iter()
                .map(|sentence| normalize(sentence))
                .filter(|normalized| !normalized.is_empty())
                .map(|normalized| EchoTerm {
                    normalized,
                    weight: ECHO_MIN_WEIGHT,
                }),
        );
        Self {
            terms,
            glossary_terms,
        }
    }

    /// Token index just past `term` when it starts at `at`.
    fn match_at(term: &EchoTerm, tokens: &[Token], at: usize) -> Option<usize> {
        let mut joined = String::new();
        let mut end = at;
        while joined.len() < term.normalized.len() {
            let token = tokens.get(end)?;
            joined.push_str(&token.normalized);
            end += 1;
            if !term.normalized.starts_with(&joined) {
                return None;
            }
        }
        (joined == term.normalized).then_some(end)
    }

    /// The longest run of prompt terms starting at token `at`: its end, its
    /// weight, and how many glossary terms it matched.
    fn run_at(&self, tokens: &[Token], at: usize) -> (usize, usize, usize) {
        let (mut position, mut weight, mut glossary) = (at, 0, 0);
        let mut next_term = 0;
        loop {
            // The later term that covers the most tokens here; ties go to
            // the earliest, so a run skips as few prompt terms as it can.
            let best = (next_term..self.terms.len())
                .filter_map(|index| {
                    Self::match_at(&self.terms[index], tokens, position).map(|end| (index, end))
                })
                .fold(None, |best: Option<(usize, usize)>, candidate| match best {
                    Some(best) if best.1 >= candidate.1 => Some(best),
                    _ => Some(candidate),
                });
            let Some((index, end)) = best else { break };
            weight += self.terms[index].weight;
            glossary += usize::from(index < self.glossary_terms);
            position = end;
            next_term = index + 1;
        }
        (position, weight, glossary)
    }

    /// Whether a matched run `at..end` is a prompt echo rather than spoken words.
    fn is_echo_run(
        &self,
        item: &str,
        tokens: &[Token],
        at: usize,
        end: usize,
        weight: usize,
        glossary: usize,
    ) -> bool {
        // The whole item reading back every glossary term is an echo even when
        // the glossary is shorter than the weight threshold.
        let whole_glossary = at == 0
            && end == tokens.len()
            && self.glossary_terms >= 2
            && glossary == self.glossary_terms;
        let bounded_before =
            at == 0 || has_sentence_boundary(&item[tokens[at - 1].end..tokens[at].start]);
        let bounded_after = end == tokens.len()
            || has_sentence_boundary(&item[tokens[end - 1].end..tokens[end].start]);
        let isolated_echo = weight >= ECHO_MIN_WEIGHT && bounded_before && bounded_after;
        let long_readback = weight >= ECHO_MIN_WEIGHT
            && self.glossary_terms > 0
            && (glossary == self.glossary_terms
                || (weight >= ECHO_LONG_MIN_WEIGHT && glossary > self.glossary_terms / 2));
        whole_glossary || isolated_echo || long_readback
    }

    /// The item with every prompt echo removed, trimmed. Text that is not an
    /// echo keeps its original casing and punctuation.
    pub(super) fn strip(&self, item: &str) -> String {
        if self.terms.is_empty() {
            return item.trim().to_owned();
        }
        let tokens = tokens(item);
        let mut kept = String::new();
        let mut copied_from = 0;
        let mut at = 0;
        while at < tokens.len() {
            let (end, weight, glossary) = self.run_at(&tokens, at);
            if end > at && self.is_echo_run(item, &tokens, at, end, weight, glossary) {
                let start = tokens[at].start;
                kept.push_str(&item[copied_from..start]);
                // Drop the punctuation after the echo too, up to the next word.
                copied_from = tokens.get(end).map_or(item.len(), |token| token.start);
                at = end;
            } else {
                at += 1;
            }
        }
        kept.push_str(&item[copied_from..]);
        kept.trim().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GLOSSARY: &str = "Anuraj-dev, qwen, grok, hyprland, omarchy, shell, ollama, MCP, \
        OpenCode, Antigravity, vidyut, grill-with-docs, unslop, haiku, Auren, waybar, gemini, \
        Claude, Claude Code, Codex, OpenAI, Anthropic, GPT, LLM, Groq, Deepgram";
    const HINT: &str = "Hinglish (Hindi mixed with English) is written in Latin script, never \
        Devanagari, e.g. 'kal subah meeting rakh lete hain, tab tak notes bhej dena'.";

    fn echo() -> PromptEcho {
        PromptEcho::new(GLOSSARY, &[HINT])
    }

    #[test]
    fn an_item_that_is_only_the_prompt_is_dropped() {
        assert_eq!(echo().strip(GLOSSARY), "");
        assert_eq!(echo().strip(&format!("{GLOSSARY}. {HINT}")), "");
        assert_eq!(echo().strip(HINT), "");
        // Case, punctuation and spacing do not hide it.
        assert_eq!(
            echo().strip("anuraj dev qwen. Grok! Hyprland omarchy shell ollama mcp"),
            ""
        );
    }

    #[test]
    fn an_echo_prefix_is_stripped_and_the_real_speech_kept() {
        let item = format!("{GLOSSARY} Okay, so let's ship the Hyprland fix today.");
        assert_eq!(
            echo().strip(&item),
            "Okay, so let's ship the Hyprland fix today."
        );
        let item = format!("We should test it. {GLOSSARY}. {HINT}");
        assert_eq!(echo().strip(&item), "We should test it.");
        // A partial read-back that skips terms is still an echo.
        assert_eq!(
            echo().strip("qwen, grok, omarchy, shell, MCP, OpenCode. Then deploy it."),
            "Then deploy it."
        );
    }

    #[test]
    fn real_sentences_naming_dictionary_words_are_kept() {
        for sentence in [
            "I asked Claude Code to fix the waybar config.",
            "Groq and Deepgram both heard it.",
            "Claude, Codex and Gemini all failed.",
            "Use Claude Code, Codex, OpenAI for this.",
            "kal subah meeting rakh lete hain, tab tak notes bhej dena",
        ] {
            assert_eq!(echo().strip(sentence), sentence);
        }
    }

    #[test]
    fn a_short_glossary_is_an_echo_only_as_the_whole_item() {
        let echo = PromptEcho::new("Voisu, Hyprland", &[]);
        assert_eq!(echo.strip("Voisu, Hyprland."), "");
        assert_eq!(
            echo.strip("Voisu, Hyprland works now."),
            "Voisu, Hyprland works now."
        );
        assert_eq!(echo.strip("Voisu."), "Voisu.");
    }

    #[test]
    fn spoken_lists_in_sentences_are_kept() {
        for sentence in [
            "Compare Claude Code, Codex, OpenAI, Anthropic, GPT today.",
            "I tried Claude Code, Codex, OpenAI, Anthropic, GPT and none worked.",
            "Claude Code, Codex, OpenAI, Anthropic, GPT are all good options.",
            "We use Claude, Codex, OpenAI, Anthropic, GPT, LLM tools daily.",
            "I compared Claude Code, Codex, OpenAI, Anthropic, GPT.",
            "Wait. Claude Code, Codex, OpenAI, Anthropic, GPT are good.",
        ] {
            assert_eq!(echo().strip(sentence), sentence);
        }
    }

    #[test]
    fn isolated_and_long_readbacks_with_speech_are_stripped() {
        assert_eq!(
            echo().strip(
                "First sentence. qwen, grok, omarchy, shell, MCP, OpenCode. Second sentence."
            ),
            "First sentence. Second sentence."
        );
        // More than half of the 26-term glossary without a sentence boundary
        // before speech is still stripped as a long read-back.
        let partial_long = "Anuraj-dev, qwen, grok, hyprland, omarchy, shell, ollama, MCP, \
            OpenCode, Antigravity, vidyut, grill-with-docs, unslop, haiku";
        assert_eq!(
            echo().strip(&format!("{partial_long} Okay, let's ship it.")),
            "Okay, let's ship it."
        );
        // A compact (>= ECHO_MIN_WEIGHT) glossary echoed in full before speech is
        // also stripped without a sentence boundary.
        let compact = PromptEcho::new(
            "Voisu, Hyprland, omarchy, waybar, Claude Code, Groq, Deepgram",
            &[],
        );
        assert_eq!(
            compact.strip(
                "Voisu, Hyprland, omarchy, waybar, Claude Code, Groq, Deepgram So the plan is simple."
            ),
            "So the plan is simple."
        );
    }

    #[test]
    fn an_empty_prompt_changes_nothing_but_whitespace() {
        assert_eq!(
            PromptEcho::default().strip("  Hello there. "),
            "Hello there."
        );
    }
}
