//! Colors of flagged messages.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlagColor {
    #[default]
    Orange,
    Red,
    Purple,
    Blue,
    Yellow,
    Green,
    Gray,
}

impl FlagColor {
    pub const ALL: [Self; 7] = [
        Self::Orange,
        Self::Red,
        Self::Purple,
        Self::Blue,
        Self::Yellow,
        Self::Green,
        Self::Gray,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Orange => "Orange",
            Self::Red => "Red",
            Self::Purple => "Purple",
            Self::Blue => "Blue",
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Gray => "Gray",
        }
    }

    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == name)
    }
}
