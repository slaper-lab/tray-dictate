use crate::enhancement::run;
use std::{env, fs, process::Command, sync::atomic::AtomicBool};

// The language codes in the M2M-100 vocabulary.
const LANGUAGES: &str = "af am ar ast az ba be bg bn br bs ca ceb cs cy da de el en es et fa ff fi fr fy ga gd gl gu ha he hi hr ht hu hy id ig ilo is it ja jv ka kk km kn ko lb lg ln lo lt lv mg mk ml mn mr ms my ne nl no ns oc or pa pl ps pt ro ru sd si sk sl so sq sr ss su sv sw ta th tl tn tr uk ur uz vi wo xh yi yo zh zu";

pub fn supports(code: &str) -> bool {
    LANGUAGES
        .split_ascii_whitespace()
        .any(|language| language == code)
}

pub fn translate(
    text: &str,
    from: &str,
    to: &str,
    canceled: &AtomicBool,
) -> Result<String, String> {
    let from = match from {
        "jw" => "jv",
        "nn" => "no",
        other => other,
    };
    if from == to {
        return Ok(text.to_owned());
    }
    if !supports(from) {
        return Err(format!(
            "The local translator does not support the detected source language ({from})."
        ));
    }
    let runtime = env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name("enhancement");
    let python = runtime.join("venv/Scripts/python.exe");
    let model = runtime.join("translation");
    if !python.is_file() || !model.join("model.bin").is_file() {
        return Err(
            "Offline translation is not installed. Run setup-enhancement.ps1 in the app folder."
                .into(),
        );
    }
    let work = tempfile::Builder::new()
        .prefix("tray-dictate-translate-")
        .tempdir()
        .map_err(|e| format!("Cannot prepare translation: {e}"))?;
    let input = work.path().join("input.txt");
    let output = work.path().join("output.txt");
    fs::write(&input, text).map_err(|e| format!("Cannot prepare translation: {e}"))?;
    run(
        Command::new(python)
            .arg("-I")
            .arg("-X")
            .arg("utf8")
            .arg("-c")
            .arg(include_str!("../assets/translate.py"))
            .arg(model)
            .arg(from)
            .arg(to)
            .arg(input)
            .arg(&output),
        "Offline translation",
        &work.path().join("translation.log"),
        canceled,
    )?;
    let translated =
        fs::read_to_string(output).map_err(|e| format!("Cannot read translation: {e}"))?;
    if translated.trim().is_empty() {
        return Err("The translator returned no text.".into());
    }
    Ok(translated)
}
