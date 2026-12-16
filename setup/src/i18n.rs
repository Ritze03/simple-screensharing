//! English and German texts. The language comes from the Windows display language (German or anything else = English);
//! `SSS_SETUP_LANG=de|en` overrides it for tests. A key is looked up in `TABLE`; a missing key shows the key itself.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    En,
    De,
}

pub fn detect() -> Lang {
    match std::env::var("SSS_SETUP_LANG").ok().as_deref() {
        Some("de") => return Lang::De,
        Some("en") => return Lang::En,
        _ => {}
    }
    #[cfg(windows)]
    {
        // LANGID: the low 10 bits are the primary language; 0x07 is German (de-DE, de-AT, de-CH, ...).
        let id = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() };
        if id & 0x3ff == 0x07 {
            return Lang::De;
        }
    }
    #[cfg(not(windows))]
    {
        let v = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().filter_map(|k| std::env::var(k).ok()).find(|v| !v.is_empty()).unwrap_or_default();
        if v.starts_with("de") {
            return Lang::De;
        }
    }
    Lang::En
}

pub fn t(lang: Lang, key: &str) -> &'static str {
    match TABLE.iter().find(|(k, _, _)| *k == key) {
        Some((_, en, de)) => match lang {
            Lang::En => en,
            Lang::De => de,
        },
        None => {
            debug_assert!(false, "missing text {key}");
            "?"
        }
    }
}

#[rustfmt::skip]
pub const TABLE: &[(&str, &str, &str)] = &[
    ("title", "Simple Screensharing Setup", "Simple Screensharing Setup"),
    ("app", "Simple Screensharing", "Simple Screensharing"),
    ("sub.home", "Share your screen with friends", "Teile deinen Bildschirm mit Freunden"),
    ("sub.loading", "Looking at your PC...", "Schaue auf deinen PC..."),
    ("sub.checking", "Looking for updates...", "Suche nach Updates..."),
    ("sub.installed", "Installed", "Installiert"),
    ("sub.uptodate", "Installed and up to date", "Installiert und aktuell"),
    ("sub.newversion", "A new version is ready", "Eine neue Version ist bereit"),
    ("sub.notinstalled", "Not installed", "Nicht installiert"),
    ("sub.done", "All done", "Alles erledigt"),
    ("sub.ask", "Uninstall the app?", "App deinstallieren?"),
    ("sub.removing", "Uninstalling", "Wird deinstalliert"),
    ("verb.install", "Installing", "Installation läuft"),
    ("verb.update", "Updating", "Update läuft"),
    ("verb.repair", "Repairing", "Reparatur läuft"),
    ("sub.prog", "{verb}. You can keep using your PC.", "{verb}. Du kannst deinen PC weiter benutzen."),
    ("home.intro", "The app is built right here on your PC, so the first install takes a while. Updates are much faster.",
        "Die App wird direkt auf deinem PC gebaut, deshalb dauert die erste Installation eine Weile. Updates gehen viel schneller."),
    ("home.needs", "What it needs", "Was gebraucht wird"),
    ("k.download", "Download", "Download"),
    ("v.download", "About 350\u{a0}MB", "Etwa 350\u{a0}MB"),
    ("k.disk", "Disk space", "Speicherplatz"),
    ("v.disk", "7\u{a0}GB free, about 5\u{a0}GB stays in use", "7\u{a0}GB frei, etwa 5\u{a0}GB bleiben belegt"),
    ("k.time", "Time", "Dauer"),
    ("v.time", "Several minutes, up to half an hour on a slow PC", "Einige Minuten, auf einem langsamen PC bis zu einer halben Stunde"),
    ("home.perm", "Windows may ask for permission once, for a Microsoft part the app needs.",
        "Windows fragt eventuell einmal um Erlaubnis, für einen Microsoft-Teil, den die App braucht."),
    ("shortcuts", "Shortcuts", "Verknüpfungen"),
    ("cb.desktop", "Desktop shortcut", "Desktop-Verknüpfung"),
    ("cb.start", "Start menu entry", "Startmenü-Eintrag"),
    ("cb.added", "Added", "Hinzugefügt"),
    ("cb.removed", "Removed", "Entfernt"),
    ("btn.cancel", "Cancel", "Abbrechen"),
    ("btn.install", "Install", "Installieren"),
    ("btn.close", "Close", "Schließen"),
    ("btn.start", "Start the app", "App starten"),
    ("btn.update", "Update", "Aktualisieren"),
    ("btn.repair", "Repair", "Reparieren"),
    ("btn.uninstall", "Uninstall", "Deinstallieren"),
    ("btn.back", "Back", "Zurück"),
    ("btn.tryagain", "Try again", "Erneut versuchen"),
    ("btn.retry", "Retry", "Erneut"),
    ("btn.copy", "Copy log", "Protokoll kopieren"),
    ("btn.copied", "Copied", "Kopiert"),
    ("btn.delete", "Delete them", "Löschen"),
    ("btn.stop", "Stop", "Anhalten"),
    ("btn.keep", "Keep going", "Weitermachen"),
    ("btn.again", "Install again", "Erneut installieren"),
    ("details", "Details", "Details"),
    ("note.stopped.install", "Stopped. Nothing was installed. Finished downloads are kept for next time.",
        "Angehalten. Es wurde nichts installiert. Fertige Downloads bleiben für das nächste Mal erhalten."),
    ("note.stopped.other", "Stopped. Your installed version still works.", "Angehalten. Deine installierte Version funktioniert weiterhin."),
    ("note.wiped", "The downloads were deleted.", "Die Downloads wurden gelöscht."),
    ("note.leftover", "Downloads from an earlier try are kept for next time ({mb} MB).",
        "Downloads eines früheren Versuchs bleiben für das nächste Mal erhalten ({mb} MB)."),
    ("act.update", "Update", "Update"),
    ("act.update.d", "Get the new version. Usually a few minutes.", "Hole die neue Version. Meist einige Minuten."),
    ("act.repair", "Repair", "Reparieren"),
    ("act.repair.d", "Builds the app again if it does not work right, and brings the newest version. Usually a few minutes.",
        "Baut die App neu, wenn sie nicht richtig funktioniert, und holt die neueste Version. Meist einige Minuten."),
    ("act.uninstall", "Uninstall", "Deinstallieren"),
    ("act.uninstall.d", "Removes the app. Your rooms and settings stay.", "Entfernt die App. Deine Räume und Einstellungen bleiben."),
    ("step.full.0", "Download the app", "App herunterladen"),
    ("step.full.1", "Download the build tools", "Build-Werkzeuge herunterladen"),
    ("step.full.2", "Download the video parts", "Videokomponenten herunterladen"),
    ("step.quick.1", "Check the build tools", "Build-Werkzeuge prüfen"),
    ("step.quick.2", "Check the video parts", "Videokomponenten prüfen"),
    ("step.3", "Build the app on this PC", "App auf diesem PC bauen"),
    ("step.4", "Put everything in place", "Alles an die richtige Stelle legen"),
    ("hint.build.full", "This is the long part: several minutes, up to half an hour on a slow PC. It cannot say how much is left.",
        "Das ist der lange Teil: einige Minuten, auf einem langsamen PC bis zu einer halben Stunde. Wie viel noch fehlt, lässt sich nicht sagen."),
    ("hint.build.quick", "This is the long part, usually a few minutes. It cannot say how much is left.",
        "Das ist der lange Teil, meist einige Minuten. Wie viel noch fehlt, lässt sich nicht sagen."),
    ("hint.before", "After the downloads, building the app is the longest part.", "Nach den Downloads ist das Bauen der App der längste Teil."),
    ("hint.almost", "Almost done.", "Fast fertig."),
    ("hint.stays", "Your current version stays until the new one is ready.", "Deine aktuelle Version bleibt, bis die neue fertig ist."),
    ("perm", "Windows is asking for permission. It is for a Microsoft part the app needs to run. Please choose Yes.",
        "Windows fragt um Erlaubnis. Es geht um einen Microsoft-Teil, den die App zum Laufen braucht. Bitte wähle Ja."),
    ("of", " of ", " von "),
    ("time", "Time so far", "Bisherige Zeit"),
    ("toolate", "It is too late to stop now, this takes only a moment", "Zum Anhalten ist es jetzt zu spät, es dauert nur einen Moment"),
    ("done.install", "Installed", "Installiert"),
    ("done.repair", "Repaired", "Repariert"),
    ("done.update", "Updated", "Aktualisiert"),
    ("done.where", "You find Simple Screensharing {where}.", "Du findest Simple Screensharing {where}."),
    ("done.desktop", "on your desktop", "auf deinem Desktop"),
    ("done.start", "in the Start menu", "im Startmenü"),
    ("done.and", " and ", " und "),
    ("done.none", "You chose no shortcuts. Open this setup again to start the app or add one.",
        "Du hast keine Verknüpfungen gewählt. Öffne dieses Setup erneut, um die App zu starten oder eine hinzuzufügen."),
    ("done.tells", "When there is a new version, the app tells you.", "Wenn es eine neue Version gibt, sagt dir die App Bescheid."),
    ("fail.install", "The install did not finish", "Die Installation wurde nicht abgeschlossen"),
    ("fail.repair", "The repair did not finish", "Die Reparatur wurde nicht abgeschlossen"),
    ("fail.update", "The update did not finish", "Das Update wurde nicht abgeschlossen"),
    ("fail.uninstall", "The uninstall did not finish", "Die Deinstallation wurde nicht abgeschlossen"),
    ("fail.network", "A download stopped several times. Check your internet connection, then try again.",
        "Ein Download ist mehrmals abgebrochen. Prüfe deine Internetverbindung und versuche es dann erneut."),
    ("fail.build", "Building the new version failed. Trying again can help. If it fails again, copy the log and send it to whoever gave you this app.",
        "Das Bauen der neuen Version ist fehlgeschlagen. Ein neuer Versuch kann helfen. Wenn es wieder fehlschlägt, kopiere das Protokoll und schicke es an die Person, von der du die App hast."),
    ("fail.oldok", "Your old version still works. Nothing was changed.", "Deine alte Version funktioniert weiterhin. Es wurde nichts geändert."),
    ("fail.kept", "Nothing was installed. Finished downloads are kept, so the next try continues from here.",
        "Es wurde nichts installiert. Fertige Downloads bleiben erhalten, der nächste Versuch macht hier weiter."),
    ("run.title", "The app is open", "Die App ist geöffnet"),
    ("run.text", "Close Simple Screensharing, then press Retry. Setup never closes it for you.",
        "Schließe Simple Screensharing und drücke dann auf Erneut. Das Setup schließt die App nie für dich."),
    ("space.title", "Not enough free space", "Nicht genug freier Speicherplatz"),
    ("space.have", "Drive {drive} has ", "Laufwerk {drive} hat "),
    ("space.need", " free. This needs ", " frei. Dafür werden "),
    ("space.needend", ".", " gebraucht."),
    ("space.need.first", " free. The first install needs ", " frei. Die erste Installation braucht "),
    ("space.end.first", ".", "."),
    ("space.free", "Free up about {more}, then press Retry. Nothing was changed.", "Gib etwa {more} frei und drücke dann auf Erneut. Es wurde nichts geändert."),
    ("ask.goes", "Goes away", "Wird entfernt"),
    ("ask.app", "The app and its shortcuts", "Die App und ihre Verknüpfungen"),
    ("ask.tools", "The build tools, about 5\u{a0}GB", "Die Build-Werkzeuge, etwa 5\u{a0}GB"),
    ("ask.stays", "Stays", "Bleibt"),
    ("ask.rooms", "Your rooms and settings", "Deine Räume und Einstellungen"),
    ("ask.again", "If you install again later, your rooms are still there. The big download starts over.",
        "Wenn du später erneut installierst, sind deine Räume noch da. Der große Download beginnt von vorn."),
    ("removing.title", "Removing the app", "Die App wird entfernt"),
    ("removing.text", "This takes a moment.", "Das dauert einen Moment."),
    ("removed.title", "Uninstalled", "Deinstalliert"),
    ("removed.text", "The app and its build tools are gone. That freed about 5\u{a0}GB.", "Die App und ihre Build-Werkzeuge sind weg. Das hat etwa 5\u{a0}GB freigegeben."),
    ("removed.kept", "Your rooms and settings were kept.", "Deine Räume und Einstellungen wurden behalten."),
    ("stop.install", "Stop installing?", "Installation anhalten?"),
    ("stop.update", "Stop updating?", "Update anhalten?"),
    ("stop.repair", "Stop repairing?", "Reparatur anhalten?"),
    ("stop.body.install", "Nothing is installed yet. Finished downloads are kept for next time.",
        "Es ist noch nichts installiert. Fertige Downloads bleiben für das nächste Mal erhalten."),
    ("stop.body.other", "Your installed version keeps working.", "Deine installierte Version funktioniert weiter."),
    ("stopping", "Stopping...", "Wird angehalten..."),
    ("err.start", "Setup could not start Windows PowerShell ({err}).", "Das Setup konnte Windows PowerShell nicht starten ({err})."),
    ("err.ended", "The installer script ended unexpectedly (exit code {code}). Copy the log and send it to whoever gave you this app.",
        "Das Installationsskript wurde unerwartet beendet (Exit-Code {code}). Kopiere das Protokoll und schicke es an die Person, von der du die App hast."),
    ("err.gpu", "Simple Screensharing Setup could not open its window: {err}", "Simple Screensharing Setup konnte sein Fenster nicht öffnen: {err}"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_unique_and_filled() {
        for (i, (k, en, de)) in TABLE.iter().enumerate() {
            assert!(!en.is_empty() && !de.is_empty(), "{k}");
            assert!(TABLE[i + 1..].iter().all(|(k2, _, _)| k2 != k), "duplicate {k}");
            // the placeholders must match in both languages
            for ph in ["{verb}", "{mb}", "{where}", "{drive}", "{more}", "{err}", "{code}"] {
                assert_eq!(en.contains(ph), de.contains(ph), "{k} {ph}");
            }
        }
    }
}
