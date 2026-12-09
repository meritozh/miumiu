pub(crate) fn tokenize(input: &str, allow_underscore: bool) -> Vec<String> {
    let is_cjk = |c: char| {
        matches!(
            c as u32,
            0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x2fa1f
        )
    };
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut cjk = Vec::new();
    let flush_word = |word: &mut String, tokens: &mut Vec<String>| {
        if !word.is_empty() {
            tokens.push(std::mem::take(word).chars().take(128).collect());
        }
    };
    let flush_cjk = |cjk: &mut Vec<char>, tokens: &mut Vec<String>| {
        for ch in cjk.iter() {
            tokens.push(ch.to_string());
        }
        for pair in cjk.windows(2) {
            tokens.push(pair.iter().collect());
        }
        cjk.clear();
    };
    for ch in input.chars().flat_map(char::to_lowercase) {
        if is_cjk(ch) {
            flush_word(&mut word, &mut tokens);
            cjk.push(ch);
        } else if ch.is_alphanumeric() || (allow_underscore && ch == '_') {
            flush_cjk(&mut cjk, &mut tokens);
            word.push(ch);
        } else {
            flush_word(&mut word, &mut tokens);
            flush_cjk(&mut cjk, &mut tokens);
        }
    }
    flush_word(&mut word, &mut tokens);
    flush_cjk(&mut cjk, &mut tokens);
    tokens
}
