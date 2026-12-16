use crate::ui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use crate::{overlay, theme::Theme, unicode};

#[derive(Clone, Copy, Debug)]
pub struct Binding {
    pub keys: &'static str,
    pub action: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub struct Section {
    pub title: &'static str,
    pub bindings: &'static [Binding],
}

const TAB_SEPARATOR: &str = " · ";

pub fn render(
    sections: &[Section],
    selected: usize,
    area: Rect,
    buffer: &mut Buffer,
    theme: &Theme,
) {
    assert!(selected < sections.len());
    let _span = nanocode_trace::info_span!(
        "tui.help.render",
        width = area.width,
        height = area.height,
        section = sections[selected].title
    )
    .entered();
    let bindings = || sections.iter().flat_map(|section| section.bindings);
    let keys_width = bindings()
        .map(|binding| unicode::width(binding.keys))
        .max()
        .unwrap_or(0);
    let action_width = bindings()
        .map(|binding| unicode::width(binding.action))
        .max()
        .unwrap_or(0);
    let rows = sections
        .iter()
        .map(|section| section.bindings.len())
        .max()
        .unwrap_or(0);
    let width = u16::try_from(keys_width + action_width + 7).unwrap_or(u16::MAX);
    let height = u16::try_from(rows + 4).unwrap_or(u16::MAX);
    let popup = overlay::centered(area, width, height);
    let inner = overlay::frame(
        popup,
        buffer,
        theme,
        "Keys",
        Some("tab or ←/→ switches section · esc to close"),
    );
    let mut lines = vec![
        tabs(sections, selected, usize::from(inner.width), theme),
        Line::default(),
    ];
    lines.extend(sections[selected].bindings.iter().map(|binding| {
        Line::from(vec![
            Span::styled(
                format!(" {:width$}  ", binding.keys, width = keys_width),
                Style::default()
                    .fg(theme.accent())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                unicode::ellipsize(
                    binding.action,
                    usize::from(inner.width).saturating_sub(keys_width + 3),
                ),
                Style::default().fg(theme.text()),
            ),
        ])
    }));
    Paragraph::new(lines).render(inner, buffer);
}

fn tabs(sections: &[Section], selected: usize, width: usize, theme: &Theme) -> Line<'static> {
    let chosen = Style::default()
        .fg(theme.accent())
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let other = Style::default().fg(theme.muted());
    let total = sections
        .iter()
        .map(|section| unicode::width(section.title))
        .sum::<usize>()
        + unicode::width(TAB_SEPARATOR) * sections.len().saturating_sub(1)
        + 1;
    if total > width {
        return Line::from(vec![
            Span::styled(format!(" {}", sections[selected].title), chosen),
            Span::styled(format!("  {}/{}", selected + 1, sections.len()), other),
        ]);
    }
    let mut spans = vec![Span::raw(" ")];
    for (index, section) in sections.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(TAB_SEPARATOR, other));
        }
        spans.push(Span::styled(
            section.title,
            if index == selected { chosen } else { other },
        ));
    }
    Line::from(spans)
}
