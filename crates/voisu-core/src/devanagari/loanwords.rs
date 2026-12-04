//! English words dictated inside Hindi, as Devanagari spells them. A
//! transcriber that writes "मॉडल" or "सर्वर" means "model" and "server";
//! sounding the letters out would give "modal" and "sarvar".
//!
//! Keys are matched loosely (see [`loose`]), so one entry covers the spelling
//! variants transcribers produce: with or without the nukta on `ज़`/`फ़`, and
//! `ॉ`/`ॅ` written as `ो`/`े`. A plural in `्स` ("क्लिप्स") looks up its stem
//! and adds `s`.
//!
//! Entries are words that are English in Hinglish dictation and are not also
//! a Hindi word: `बस` ("just"), `कार` and `पुल` ("bridge") are left out.

use std::collections::HashMap;
use std::sync::OnceLock;

const LOANWORDS: &[(&str, &str)] = &[
    // Software work.
    ("ऐप", "app"),
    ("एप", "app"),
    ("एक्यूरेसी", "accuracy"),
    ("अकाउंट", "account"),
    ("ऑडियो", "audio"),
    ("बैकअप", "backup"),
    ("बेंचमार्क", "benchmark"),
    ("बाइंडिंग", "binding"),
    ("ब्रांच", "branch"),
    ("ब्राउज़र", "browser"),
    ("बग", "bug"),
    ("बिल्ड", "build"),
    ("बटन", "button"),
    ("चैट", "chat"),
    ("चेक", "check"),
    ("क्लिक", "click"),
    ("क्लिप", "clip"),
    ("क्लिपबोर्ड", "clipboard"),
    ("क्लोज", "close"),
    ("क्लाउड", "cloud"),
    ("कोड", "code"),
    ("कमांड", "command"),
    ("कमेंट", "comment"),
    ("कमिट", "commit"),
    ("कंप्यूटर", "computer"),
    ("कॉन्फिग", "config"),
    ("कॉन्फ़िगरेशन", "configuration"),
    ("कॉपी", "copy"),
    ("डेटा", "data"),
    ("डाटा", "data"),
    ("डेटाबेस", "database"),
    ("डिलीट", "delete"),
    ("डिज़ाइन", "design"),
    ("डेस्कटॉप", "desktop"),
    ("डेव", "dev"),
    ("डेवलपर", "developer"),
    ("डेवलपमेंट", "development"),
    ("डॉक", "doc"),
    ("डॉक्यूमेंट", "document"),
    ("डाउनलोड", "download"),
    ("एडिट", "edit"),
    ("ईमेल", "email"),
    ("एरर", "error"),
    ("फास्ट", "fast"),
    ("फीचर", "feature"),
    ("फ़ाइल", "file"),
    ("फिक्स", "fix"),
    ("फ़ोल्डर", "folder"),
    ("फॉन्ट", "font"),
    ("फॉर्मेट", "format"),
    ("फॉर्मेटर", "formatter"),
    ("फंक्शन", "function"),
    ("इंस्टॉल", "install"),
    ("इंटरनेट", "internet"),
    ("इश्यू", "issue"),
    ("जर्नल", "journal"),
    ("कीबाइंडिंग", "keybinding"),
    ("कीबोर्ड", "keyboard"),
    ("लेटेंसी", "latency"),
    ("लेआउट", "layout"),
    ("लिंक", "link"),
    ("लिनक्स", "linux"),
    ("लिस्ट", "list"),
    ("लोड", "load"),
    ("लोकल", "local"),
    ("लॉगिन", "login"),
    ("मशीन", "machine"),
    ("मर्ज", "merge"),
    ("मैसेज", "message"),
    ("माइक", "mic"),
    ("मोबाइल", "mobile"),
    ("मोड", "mode"),
    ("मॉडल", "model"),
    ("माउस", "mouse"),
    ("नेम", "name"),
    ("नेमिंग", "naming"),
    ("नेटवर्क", "network"),
    ("नोटिफिकेशन", "notification"),
    ("ऑफलाइन", "offline"),
    ("ऑनलाइन", "online"),
    ("ओपन", "open"),
    ("ऑप्शन", "option"),
    ("पेज", "page"),
    ("पासवर्ड", "password"),
    ("पेस्ट", "paste"),
    ("प्रॉब्लम", "problem"),
    ("प्रोसेस", "process"),
    ("प्रोडक्ट", "product"),
    ("प्रोडक्शन", "production"),
    ("प्रोजेक्ट", "project"),
    ("प्रॉम्प्ट", "prompt"),
    ("प्रॉपर", "proper"),
    ("प्रोवाइडर", "provider"),
    ("पुश", "push"),
    ("क्वालिटी", "quality"),
    ("रिकॉर्ड", "record"),
    ("रिकार्ड", "record"),
    ("रिकॉर्डिंग", "recording"),
    ("रिकार्डिंग", "recording"),
    ("रेफरेंस", "reference"),
    ("रिफ्रेश", "refresh"),
    ("रिलीज़", "release"),
    ("रीलोड", "reload"),
    ("रिप्लाई", "reply"),
    ("रिपोर्ट", "report"),
    ("रीस्टार्ट", "restart"),
    ("रिस्टार्ट", "restart"),
    ("रिजल्ट", "result"),
    ("रिज़ल्ट", "result"),
    ("रिव्यू", "review"),
    ("सेव", "save"),
    ("स्क्रीन", "screen"),
    ("स्क्रीनशॉट", "screenshot"),
    ("स्क्रिप्ट", "script"),
    ("सर्च", "search"),
    ("सिलेक्ट", "select"),
    ("सेंड", "send"),
    ("सर्वर", "server"),
    ("सर्विस", "service"),
    ("सेटिंग", "setting"),
    ("शेयर", "share"),
    ("स्लो", "slow"),
    ("स्पीड", "speed"),
    ("स्टार्ट", "start"),
    ("स्टेटस", "status"),
    ("स्टॉप", "stop"),
    ("सपोर्ट", "support"),
    ("सपोर्टेड", "supported"),
    ("स्विच", "switch"),
    ("सिंक", "sync"),
    ("सिस्टम", "system"),
    ("टैब", "tab"),
    ("टारगेट", "target"),
    ("टास्क", "task"),
    ("टीम", "team"),
    ("टर्मिनल", "terminal"),
    ("टेस्ट", "test"),
    ("टेस्टिंग", "testing"),
    ("थीम", "theme"),
    ("टाइम", "time"),
    ("टाइमआउट", "timeout"),
    ("ट्रांसक्रिप्ट", "transcript"),
    ("ट्रांसक्रिप्शन", "transcription"),
    ("ट्राई", "try"),
    ("टाइप", "type"),
    ("अनट्रैक्ड", "untracked"),
    ("अपडेट", "update"),
    ("अपलोड", "upload"),
    ("यूज़", "use"),
    ("यूज़र", "user"),
    ("वर्ज़न", "version"),
    ("वीडियो", "video"),
    ("वॉल्यूम", "volume"),
    ("वेबसाइट", "website"),
    ("वाईफाई", "wifi"),
    ("विंडो", "window"),
    // Everyday English.
    ("बैंक", "bank"),
    ("बैटरी", "battery"),
    ("बुकिंग", "booking"),
    ("कॉल", "call"),
    ("कार्ड", "card"),
    ("चार्ज", "charge"),
    ("डेडलाइन", "deadline"),
    ("डिलीवरी", "delivery"),
    ("फ्लाइट", "flight"),
    ("फ्री", "free"),
    ("ग्रुप", "group"),
    ("हेलो", "hello"),
    ("हैलो", "hello"),
    ("होटल", "hotel"),
    ("आइडिया", "idea"),
    ("मीटिंग", "meeting"),
    ("मिनट", "minute"),
    ("मंडे", "monday"),
    ("मॉर्निंग", "morning"),
    ("नंबर", "number"),
    ("नोट", "note"),
    ("ऑफिस", "office"),
    ("ओके", "okay"),
    ("ऑर्डर", "order"),
    ("पेमेंट", "payment"),
    ("फ़ोन", "phone"),
    ("प्लान", "plan"),
    ("प्लीज़", "please"),
    ("रिचार्ज", "recharge"),
    ("सॉरी", "sorry"),
    ("संडे", "sunday"),
    ("थैंक", "thank"),
    ("टिकट", "ticket"),
    ("ट्रेन", "train"),
    ("वीकेंड", "weekend"),
];

/// The lookup form of a normalized word: `ज़`/`फ़` lose the nukta (a
/// transcriber may omit it on a loan), `ॉ`/`ॅ` become `ो`/`े` and `ऑ`/`ऍ`
/// become `ओ`/`ए`. Other nukta letters (`ड़`, `ढ़`) are distinct sounds and
/// keep it: `मोड़` ("turn") is not `मोड` ("mode").
fn loose(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut chars = word.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            'ज' | 'फ' => {
                out.push(ch);
                if chars.peek() == Some(&super::NUKTA) {
                    chars.next();
                }
            }
            'ॉ' => out.push('ो'),
            'ॅ' => out.push('े'),
            'ऑ' => out.push('ओ'),
            'ऍ' => out.push('ए'),
            _ => out.push(ch),
        }
    }
    out
}

fn table() -> &'static HashMap<String, &'static str> {
    static TABLE: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    TABLE.get_or_init(|| {
        LOANWORDS
            .iter()
            .map(|(key, latin)| (loose(&super::normalize(key)), *latin))
            .collect()
    })
}

/// The English spelling of `word` (already [`super::normalize`]d), if it is a
/// known loan or the `्स` plural of one.
pub(super) fn loanword(word: &str) -> Option<String> {
    let key = loose(word);
    if let Some(latin) = table().get(&key) {
        return Some((*latin).to_owned());
    }
    let stem = key.strip_suffix("्स")?;
    table().get(stem).map(|latin| format!("{latin}s"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_unique_after_loosening() {
        let mut seen = HashMap::new();
        for (key, latin) in LOANWORDS {
            let loose_key = loose(&super::super::normalize(key));
            if let Some(previous) = seen.insert(loose_key, *latin) {
                assert_eq!(previous, *latin, "{key} maps to two spellings");
            }
        }
    }
}
