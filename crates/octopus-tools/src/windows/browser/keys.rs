use serde_json::{Value, json};

pub(super) struct Key {
    key: String,
    code: String,
    windows_code: u32,
    modifiers: u32,
    text: String,
}

impl Key {
    pub(super) fn event(&self, pressed: bool) -> Value {
        let kind = if !pressed {
            "keyUp"
        } else if self.text.is_empty() {
            "rawKeyDown"
        } else {
            "keyDown"
        };
        let mut event = json!({"type":kind, "key":self.key, "code":self.code, "modifiers":self.modifiers,
            "windowsVirtualKeyCode":self.windows_code});
        if pressed && !self.text.is_empty() {
            event["text"] = json!(self.text);
        }
        event
    }
}

pub(super) fn parse(input: &str) -> Result<Key, String> {
    let (modifiers, key) = input.rsplit_once('+').unwrap_or(("", input));
    let mut flags = 0;
    for part in modifiers.split('+').filter(|part| !part.is_empty()) {
        flags |= match part {
            "Alt" => 1,
            "Control" | "Ctrl" => 2,
            "Meta" => 4,
            "Shift" => 8,
            _ => return Err("Unsupported browser key modifier.".into()),
        }
    }
    let mut result = Key {
        key: key.into(),
        code: key.into(),
        windows_code: 0,
        modifiers: flags,
        text: String::new(),
    };
    let code = match key {
        "Enter" => {
            result.text = "\r".into();
            13
        }
        "Tab" => 9,
        "Backspace" => 8,
        "Escape" => 27,
        "Delete" => 46,
        "Insert" => 45,
        "Home" => 36,
        "End" => 35,
        "PageUp" => 33,
        "PageDown" => 34,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        "Space" | " " => {
            result.key = " ".into();
            result.code = "Space".into();
            result.text = " ".into();
            32
        }
        key if key.chars().count() == 1 && !key.chars().next().unwrap().is_control() => {
            let mut ch = key.chars().next().unwrap();
            if flags & 8 != 0 {
                ch = ch.to_ascii_uppercase();
            }
            result.key = ch.to_string();
            result.text = result.key.clone();
            if ch.is_ascii_alphabetic() {
                result.code = format!("Key{}", ch.to_ascii_uppercase());
                ch.to_ascii_uppercase() as u32
            } else if ch.is_ascii_digit() {
                result.code = format!("Digit{ch}");
                ch as u32
            } else {
                result.code.clear();
                0
            }
        }
        _ => return Err("Unsupported browser key.".into()),
    };
    result.windows_code = code;
    if flags & 7 != 0 {
        result.text.clear();
    }
    Ok(result)
}
