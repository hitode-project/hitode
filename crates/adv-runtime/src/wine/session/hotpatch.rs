//! The exports each game needs NOP hot-patch slack for, kept on the prefix
//! between runs (WINE-SRC-6).
use std::path::Path;

use adv_nt::hotpatch::Choice;

/// One `game\tmodule!export` line per export, the game by its host path.
const FILE: &str = ".hitode-hotpatch";

/// The exports the game at `exe` needs NOP slack for.
pub(super) fn load(prefix: &Path, exe: Option<&Path>) -> Choice {
    let choice = Choice::default();
    let (Some(exe), Ok(text)) = (exe, std::fs::read_to_string(prefix.join(FILE))) else {
        return choice;
    };
    let exe = exe.to_string_lossy();
    choice.0.borrow_mut().extend(
        text.lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(game, _)| *game == exe)
            .map(|(_, name)| name.to_owned()),
    );
    choice
}

/// Keeps `choice` as the exports the game at `exe` needs NOP slack for.
pub(super) fn save(prefix: &Path, exe: &Path, choice: &Choice) -> Result<(), String> {
    let exe = exe.to_string_lossy();
    if exe.contains(['\t', '\n']) {
        return Ok(());
    }
    let path = prefix.join(FILE);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| line.split_once('\t').is_some_and(|(game, _)| game != exe))
        .map(str::to_owned)
        .collect();
    lines.extend(
        choice
            .0
            .borrow()
            .iter()
            .map(|name| format!("{exe}\t{name}")),
    );
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SRC-6
    #[test]
    fn choices_stay_with_their_game() {
        let prefix = std::env::temp_dir().join(format!("adv-hotpatch-{}", std::process::id()));
        std::fs::create_dir_all(&prefix).unwrap();
        let (one, two) = (Path::new("/games/one.exe"), Path::new("/games/two.exe"));
        let choice = Choice::default();
        choice.0.borrow_mut().insert("gdi32.dll!CreateFontA".into());
        save(&prefix, one, &choice).unwrap();
        choice.0.borrow_mut().insert("user32.dll!DrawTextA".into());
        save(&prefix, two, &choice).unwrap();
        choice.0.borrow_mut().remove("gdi32.dll!CreateFontA");
        save(&prefix, two, &choice).unwrap();
        let names = |exe| load(&prefix, Some(exe)).0.borrow().clone();
        assert_eq!(
            names(one).into_iter().collect::<Vec<_>>(),
            ["gdi32.dll!CreateFontA"]
        );
        assert_eq!(
            names(two).into_iter().collect::<Vec<_>>(),
            ["user32.dll!DrawTextA"]
        );
        assert!(load(&prefix, None).0.borrow().is_empty());
        std::fs::remove_dir_all(prefix).unwrap();
    }
}
