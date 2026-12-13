//! File-transfer intent shared by internal drags and Windows OLE drops.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum DropAction {
    Choose = -1,
    Move = 0,
    Copy = 1,
    Link = 2,
}

impl DropAction {
    pub fn with_default(self, preference: i32) -> Self {
        match (self, preference) {
            (Self::Choose, 1) => Self::Move,
            (Self::Choose, 2) => Self::Copy,
            (Self::Choose, 3) => Self::Link,
            _ => self,
        }
    }

    pub fn from_modifiers(control: bool, shift: bool) -> Self {
        // Preserve the existing Ctrl behavior when both modifiers are held.
        if control {
            Self::Copy
        } else if shift {
            Self::Move
        } else {
            Self::Choose
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_applies_only_to_undecided_drops() {
        use DropAction::*;
        for (index, expected) in [(0, Choose), (1, Move), (2, Copy), (3, Link), (4, Choose)] {
            assert_eq!(Choose.with_default(index), expected);
            assert_eq!(Copy.with_default(index), Copy);
            assert_eq!(Move.with_default(index), Move);
        }
    }

    #[test]
    fn explicit_modifiers_override_the_action_menu() {
        assert_eq!(DropAction::from_modifiers(false, false), DropAction::Choose);
        assert_eq!(DropAction::from_modifiers(false, true), DropAction::Move);
        assert_eq!(DropAction::from_modifiers(true, false), DropAction::Copy);
        assert_eq!(DropAction::from_modifiers(true, true), DropAction::Copy);
    }
}
