//! Redrawable lists use consistent spacing between siblings.

use crate::terminal_hyperlinks::HyperlinkLine;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ListSpacing {
    /// Preserve the historical spacing for terminal-owned scrollback.
    #[default]
    AfterMultiline,
    /// Do not add separators between siblings.
    #[cfg(test)]
    Compact,
    /// Separate all ordered siblings and any unordered siblings in a list with a multirow item.
    Uniform,
}

#[derive(Default)]
pub(super) struct UniformList {
    pub(super) has_item: bool,
    pub(super) keep_separators: bool,
    pub(super) separators: Vec<usize>,
}

impl UniformList {
    pub(super) fn finish(self, lines: &mut Vec<HyperlinkLine>) {
        if self.keep_separators {
            return;
        }
        let mut separators = self.separators.into_iter().peekable();
        let Some(&start) = separators.peek() else {
            return;
        };
        // Only remove this list's provisional separators, preserving source and link metadata.
        let tail = lines.split_off(start);
        lines.extend(tail.into_iter().enumerate().filter_map(|(offset, line)| {
            if separators.peek() == Some(&(start + offset)) {
                separators.next();
                None
            } else {
                Some(line)
            }
        }));
    }
}
