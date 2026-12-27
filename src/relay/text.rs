//! What `rdc share` prints, for people who may not read English.

use super::Notice;
use crate::server::audit::sanitize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    En,
    Nl,
}

/// Error contexts and the relay's reasons for ending a session.
const DUTCH: &[(&str, &str)] = &[
    ("the code expired", "de code is verlopen"),
    ("no activity", "er gebeurde een tijd niets"),
    ("the time limit was reached", "de maximale tijd is om"),
    ("malformed reply", "deze computer stuurde een ongeldig antwoord"),
    (
        "too many computers are waiting, try again in a minute",
        "er wachten te veel computers, probeer het over een minuut opnieuw",
    ),
    ("could not reach the relay", "kan de server niet bereiken, controleer de internetverbinding"),
    ("the relay stopped responding", "de server reageert niet meer"),
    ("the relay closed the connection", "de server heeft de verbinding verbroken"),
    ("lost the connection to the relay", "de verbinding met de server is weggevallen"),
    ("unexpected message from the relay", "onverwacht bericht van de server"),
    ("malformed request from the relay", "ongeldige opdracht van de server"),
    (
        "the relay sent a request before anyone entered the code",
        "de server stuurde een opdracht voordat iemand de code had ingevoerd",
    ),
    ("opening the audit log", "kan het logboek niet openen"),
    ("audit stream", "kan het logboek niet doorsturen"),
];

impl Lang {
    /// The display language of Windows, or the locale of the environment elsewhere.
    pub fn detect() -> Self {
        #[cfg(target_os = "windows")]
        return Self::from_windows(unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() });
        #[cfg(not(target_os = "windows"))]
        Self::from_locale(
            &["LC_ALL", "LC_MESSAGES", "LANG"]
                .iter()
                .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
                .unwrap_or_default(),
        )
    }

    /// The low ten bits of a Windows language id are the language, the rest is the region.
    #[cfg(any(target_os = "windows", test))]
    fn from_windows(id: u16) -> Self {
        const LANG_DUTCH: u16 = 0x13;
        if id & 0x3ff == LANG_DUTCH { Self::Nl } else { Self::En }
    }

    #[cfg(any(not(target_os = "windows"), test))]
    fn from_locale(locale: &str) -> Self {
        if locale.split(['_', '.', '@']).next() == Some("nl") { Self::Nl } else { Self::En }
    }

    fn pick(self, en: String, nl: String) -> String {
        match self {
            Self::En => en,
            Self::Nl => nl,
        }
    }

    fn translate(self, text: &str) -> String {
        let dutch = DUTCH.iter().find(|(en, _)| self == Self::Nl && *en == text);
        dutch.map_or(text, |(_, nl)| nl).to_string()
    }

    pub(super) fn notice(self, n: &Notice) -> String {
        match n {
            Notice::Code { code, valid_secs } => {
                let (code, minutes) = (sanitize(code), valid_secs / 60);
                self.pick(
                    format!(
                        "\n    Code: {code}\n\nIt works once, within {minutes} minutes. Whoever you give it to can see \
                         and control this computer.\nClose this window or press Ctrl+C to stop."
                    ),
                    format!(
                        "\n    Code: {code}\n\nDe code werkt één keer, binnen {minutes} minuten. Wie je de code geeft, \
                         kan deze computer zien en bedienen.\nSluit dit venster of druk op Ctrl+C om te stoppen."
                    ),
                )
            }
            Notice::Paired => self.pick(
                "Connected. This computer is now being controlled. Close this window to stop.".into(),
                "Verbonden. Deze computer wordt nu op afstand bediend. Sluit dit venster om te stoppen.".into(),
            ),
            Notice::Ended { reason } => {
                let reason = self.translate(&sanitize(reason));
                self.pick(format!("Ended by the relay: {reason}."), format!("De verbinding is gestopt: {reason}."))
            }
        }
    }

    pub(super) fn logged_in(self, path: &std::path::Path) -> String {
        let path = path.display();
        self.pick(format!("Every action is logged in {path}"), format!("Alle acties worden bijgehouden in {path}"))
    }

    pub(super) fn time_is_up(self, hours: u64) -> String {
        self.pick(
            format!("Stopped after {hours} hours. Start again if you still need help."),
            format!("Gestopt na {hours} uur. Start het programma opnieuw als je nog hulp nodig hebt."),
        )
    }

    pub(super) fn stopped(self) -> String {
        self.pick(
            "Stopped. Nobody can control this computer any more.".into(),
            "Gestopt. Niemand kan deze computer nog bedienen.".into(),
        )
    }

    pub fn press_enter(self) -> String {
        self.pick("Press Enter to close this window.".into(), "Druk op Enter om dit venster te sluiten.".into())
    }

    /// Details from the system or a library keep their own language.
    pub fn error(self, e: &anyhow::Error) -> String {
        let causes: Vec<_> = e.chain().map(|c| self.translate(&c.to_string())).collect();
        self.pick("Error: ".into(), "Fout: ".into()) + &causes.join(": ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The string literals that directly follow `marker`.
    fn literals<'a>(source: &'a str, marker: &'a str) -> impl Iterator<Item = &'a str> {
        source.split(marker).skip(1).map(|rest| rest.split('"').next().unwrap())
    }

    #[test]
    fn every_message_has_a_dutch_text() {
        let share = include_str!("share.rs");
        let messages: Vec<_> = literals(include_str!("server.rs"), "return Some(\"")
            .chain(literals(include_str!("server.rs"), "None => Some(\""))
            .chain(literals(share, ".context(\""))
            .chain(literals(share, "bail!(\""))
            .collect();
        assert!(messages.len() >= DUTCH.len());
        for m in messages {
            assert_ne!(Lang::Nl.translate(m), m, "add {m:?} to DUTCH");
        }
    }

    #[test]
    fn picks_dutch_only_for_dutch_systems() {
        assert_eq!([0x0413, 0x0813].map(Lang::from_windows), [Lang::Nl; 2]);
        assert_eq!([0x0409, 0x0407, 0].map(Lang::from_windows), [Lang::En; 3]);
        assert_eq!(["nl_BE.UTF-8", "nl"].map(Lang::from_locale), [Lang::Nl; 2]);
        assert_eq!(["en_US.UTF-8", "C", "", "nlx"].map(Lang::from_locale), [Lang::En; 4]);
    }

    #[test]
    fn translates_errors_and_reasons_but_keeps_details() {
        let e = anyhow::anyhow!("os error 11001").context("could not reach the relay");
        assert_eq!(Lang::En.error(&e), "Error: could not reach the relay: os error 11001");
        assert!(Lang::Nl.error(&e).starts_with("Fout: kan de server niet bereiken"));
        assert!(Lang::Nl.error(&e).ends_with(": os error 11001"));
        let ended = Lang::Nl.notice(&Notice::Ended { reason: "the code expired".into() });
        assert_eq!(ended, "De verbinding is gestopt: de code is verlopen.");
        assert!(!Lang::Nl.notice(&Notice::Ended { reason: "\u{1b}[2J".into() }).contains('\u{1b}'));
    }
}
