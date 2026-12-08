//! The emoji panel's pages, ported from the Town phone keyboard: the sign on each tab, the
//! page's name and its emojis. Drawn through the glyph fallback, so they add no font bytes.

/// One page of the emoji panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmojiCategory {
    /// The sign on the page's tab.
    pub icon: &'static str,
    /// The page's name, for accessibility.
    pub name: &'static str,
    /// The page's emojis, each one person-visible character.
    pub emojis: &'static [&'static str],
}

/// The emoji panel's pages, in tab order.
pub const EMOJI_CATEGORIES: &[EmojiCategory] = &[
    EmojiCategory {
        icon: "\u{1F600}",
        name: "Smileys",
        emojis: &[
            "😀", "😄", "😁", "😆", "😅", "😂", "🤣", "🙂", "😉", "😊",
            "😇", "🥰", "😍", "😘", "😋", "😜", "🤔", "🤨", "😐", "🙄",
            "😏", "😬", "😌", "😴", "😷", "🤒", "🤯", "🥳", "😎", "🤓",
            "😕", "😟", "😮", "😲", "🥺", "😢", "😭", "😱", "😤", "😡",
        ],
    },
    EmojiCategory {
        icon: "\u{1F44B}",
        name: "Hands",
        emojis: &[
            "👋", "🤚", "✋", "👌", "🤌", "🤏", "✌️", "🤞", "🤟", "🤘",
            "🤙", "👈", "👉", "👆", "👇", "☝️", "👍", "👎", "✊", "👊",
            "👏", "🙌", "👐", "🤲", "🤝", "🙏", "💪", "👀",
        ],
    },
    EmojiCategory {
        icon: "\u{1F389}",
        name: "Reactions and things",
        emojis: &[
            "🎉", "🎊", "✨", "🔥", "💯", "⭐", "🌟", "💡", "🚀", "🏆",
            "🎯", "🎁", "🎂", "🍕", "☕", "🍻", "💻", "📱", "📷", "🎵",
            "📌", "📎", "✏️", "📝", "📅", "⏰", "🔧", "🐛",
        ],
    },
    EmojiCategory {
        icon: "\u{1F33F}",
        name: "Symbols and nature",
        emojis: &[
            "❤️", "🧡", "💛", "💚", "💙", "💜", "🖤", "💔", "✅", "❌",
            "❓", "❗", "⚠️", "➕", "➡️", "🔁", "🌿", "🌱", "🌳", "🌸",
            "🌻", "🍀", "🌍", "☀️", "🌙", "🌧️", "🐶", "🐱",
        ],
    },
];
