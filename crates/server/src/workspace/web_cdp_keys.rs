//! 可打印 ASCII 符号到 Chrome CDP `code` / `virtualKeyCode` / `Shift` 的映射表。

pub(super) fn map_ascii_symbol(ch: char) -> Option<(&'static str, u32, bool)> {
    const TABLE: &[(char, &str, u32, bool)] = &[
        ('!', "Digit1", 49, true),
        ('@', "Digit2", 50, true),
        ('#', "Digit3", 51, true),
        ('$', "Digit4", 52, true),
        ('%', "Digit5", 53, true),
        ('^', "Digit6", 54, true),
        ('&', "Digit7", 55, true),
        ('*', "Digit8", 56, true),
        ('(', "Digit9", 57, true),
        (')', "Digit0", 48, true),
        ('-', "Minus", 189, false),
        ('_', "Minus", 189, true),
        ('=', "Equal", 187, false),
        ('+', "Equal", 187, true),
        ('[', "BracketLeft", 219, false),
        ('{', "BracketLeft", 219, true),
        (']', "BracketRight", 221, false),
        ('}', "BracketRight", 221, true),
        ('\\', "Backslash", 220, false),
        ('|', "Backslash", 220, true),
        (';', "Semicolon", 186, false),
        (':', "Semicolon", 186, true),
        ('\'', "Quote", 222, false),
        ('"', "Quote", 222, true),
        ('`', "Backquote", 192, false),
        ('~', "Backquote", 192, true),
        (',', "Comma", 188, false),
        ('<', "Comma", 188, true),
        ('.', "Period", 190, false),
        ('>', "Period", 190, true),
        ('/', "Slash", 191, false),
        ('?', "Slash", 191, true),
    ];
    TABLE
        .iter()
        .find(|&&(c, _, _, _)| c == ch)
        .map(|&(_, code, vk, shift)| (code, vk, shift))
}
