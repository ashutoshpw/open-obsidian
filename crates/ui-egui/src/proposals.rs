//! Review of the changes that agents proposed: nothing reaches the vault until it is accepted
//! here, one file at a time, from the diff on screen.

use eframe::egui;
use openobsidian_engine::{
    ChangeState, DiffLine, DiffLineKind, Proposal, ProposalList, VaultSession, diff_lines,
};
use std::path::PathBuf;

/// The "Proposed changes" window.
#[derive(Default)]
pub(crate) struct ProposalReview {
    open: bool,
    /// Vault the queue below belongs to.
    root: Option<PathBuf>,
    queue: ProposalList,
    queue_error: Option<String>,
    selected: Option<Selected>,
    outcome: Option<Result<&'static str, String>>,
}

/// The change on screen, exactly as it was when the diff was made.
struct Selected {
    proposal: Proposal,
    index: usize,
    diff: Vec<DiffLine>,
    /// The file is no longer what the change was made against, or what applying it left.
    stale: bool,
}

#[derive(Clone, Copy)]
enum Decision {
    Accept,
    Reject,
    Undo,
}

impl Selected {
    fn new(session: &VaultSession, proposal: Proposal, index: usize) -> Option<Self> {
        let change = proposal.changes.get(index)?;
        let expected = match &change.state {
            ChangeState::Applied { revision } => Some(revision),
            _ => change.base_revision.as_ref(),
        };
        let stale = match (session.read(&change.path), expected) {
            (Ok(read), Some(revision)) => read.revision_sha256 != *revision,
            (Ok(_), None) => true,
            (Err(_), expected) => expected.is_some(),
        };
        let diff = diff_lines(&change.base_content, &change.content);
        Some(Self {
            proposal,
            index,
            diff,
            stale,
        })
    }
}

impl ProposalReview {
    /// The button that opens the window.
    pub(crate) fn toggle(&mut self, ui: &mut egui::Ui) {
        if ui
            .toggle_value(&mut self.open, "Proposed changes")
            .changed()
        {
            // Read the queue again each time the window is opened.
            self.root = None;
        }
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context, session: Option<&VaultSession>) {
        if !self.open {
            return;
        }
        if let Some(session) = session
            && self.root.as_deref() != Some(session.root_path())
        {
            self.root = Some(session.root_path().to_path_buf());
            self.selected = None;
            self.outcome = None;
            self.reload(session);
        }
        let mut open = true;
        egui::Window::new("Proposed changes")
            .open(&mut open)
            .default_size([680.0, 480.0])
            .show(ctx, |ui| match session {
                Some(session) => self.contents(ui, session),
                None => {
                    ui.label("Open a vault to review the changes proposed for it.");
                }
            });
        self.open = open;
    }

    fn reload(&mut self, session: &VaultSession) {
        match session.proposal_queue().list() {
            Ok(queue) => {
                self.queue = queue;
                self.queue_error = None;
            }
            Err(error) => {
                self.queue = ProposalList::default();
                self.queue_error = Some(error.to_string());
            }
        }
        self.selected = self.selected.take().and_then(|selected| {
            let proposal = self
                .queue
                .proposals
                .iter()
                .find(|proposal| proposal.id == selected.proposal.id)?;
            Selected::new(session, proposal.clone(), selected.index)
        });
    }

    fn contents(&mut self, ui: &mut egui::Ui, session: &VaultSession) {
        ui.label("Nothing changes in the vault until you accept it here.");
        if ui.button("Refresh proposals").clicked() {
            self.outcome = None;
            self.reload(session);
        }
        if let Some(error) = &self.queue_error {
            ui.colored_label(egui::Color32::RED, error);
        }
        for unreadable in &self.queue.unreadable {
            ui.colored_label(
                egui::Color32::YELLOW,
                format!("Unreadable proposal {}", visible(unreadable)),
            );
        }
        match &self.outcome {
            Some(Ok(status)) => {
                ui.label(*status);
            }
            Some(Err(error)) => {
                ui.colored_label(egui::Color32::RED, error);
            }
            None => {}
        }
        if self.queue.proposals.is_empty() {
            ui.label("No proposals.");
            return;
        }

        let mut review = None;
        egui::ScrollArea::vertical()
            .id_salt("proposal-list")
            .max_height(160.0)
            .show(ui, |ui| {
                for proposal in &self.queue.proposals {
                    ui.strong(format!(
                        "{} ({})",
                        visible(&proposal.title),
                        proposal.kind.name()
                    ));
                    for (index, change) in proposal.changes.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let label = format!("Review {}", visible(&change.path));
                            if ui.button(label).clicked() {
                                review = Some((proposal.clone(), index));
                            }
                            ui.label(state_label(&change.state));
                        });
                    }
                }
            });
        if let Some((proposal, index)) = review {
            self.outcome = None;
            self.selected = Selected::new(session, proposal, index);
        }

        if let Some(decision) = self.selected.as_ref().and_then(|s| show_change(ui, s)) {
            self.decide(session, decision);
        }
    }

    fn decide(&mut self, session: &VaultSession, decision: Decision) {
        let Some(selected) = &self.selected else {
            return;
        };
        let queue = session.proposal_queue();
        let (proposal, index) = (&selected.proposal, selected.index);
        let result = match decision {
            Decision::Accept => queue
                .apply(session, proposal, index)
                .map(|()| "Change applied."),
            Decision::Reject => queue.reject(proposal, index).map(|()| "Change rejected."),
            Decision::Undo => queue
                .undo(session, proposal, index)
                .map(|()| "Change undone."),
        };
        self.outcome = Some(result.map_err(|error| error.to_string()));
        self.reload(session);
    }
}

/// The diff of one change and what can be done with it.
fn show_change(ui: &mut egui::Ui, selected: &Selected) -> Option<Decision> {
    let change = selected.proposal.changes.get(selected.index)?;
    ui.separator();
    let what = if change.base_revision.is_some() {
        "Edit"
    } else {
        "New note"
    };
    ui.strong(format!("{what}: {}", visible(&change.path)));
    for evidence in &selected.proposal.evidence {
        ui.label(format!("Evidence: {}", visible(evidence)));
    }
    let mut decision = None;
    ui.horizontal(|ui| match &change.state {
        ChangeState::Pending => {
            if ui
                .add_enabled(!selected.stale, egui::Button::new("Accept"))
                .clicked()
            {
                decision = Some(Decision::Accept);
            }
            if ui.button("Reject").clicked() {
                decision = Some(Decision::Reject);
            }
        }
        ChangeState::Applied { .. } => {
            if ui
                .add_enabled(!selected.stale, egui::Button::new("Undo"))
                .clicked()
            {
                decision = Some(Decision::Undo);
            }
        }
        state => {
            ui.label(state_label(state));
        }
    });
    if selected.stale && matches!(change.state, ChangeState::Pending) {
        ui.colored_label(
            egui::Color32::YELLOW,
            "The file changed since this was proposed, so it cannot be applied.",
        );
    }
    if selected.stale && matches!(change.state, ChangeState::Applied { .. }) {
        ui.colored_label(
            egui::Color32::YELLOW,
            "The file changed since this was applied, so it cannot be undone.",
        );
    }
    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
    egui::ScrollArea::both()
        .id_salt(("proposal-diff", &selected.proposal.id, selected.index))
        .auto_shrink([false, true])
        .show_rows(ui, row_height, selected.diff.len(), |ui, rows| {
            for line in &selected.diff[rows] {
                let (text, color) = diff_row(line, ui.visuals().text_color());
                ui.add(
                    egui::Label::new(egui::RichText::new(text).monospace().color(color))
                        .wrap_mode(egui::TextWrapMode::Extend),
                );
            }
        });
    decision
}

/// One diff line with its marker. Changed lines also say how they end.
fn diff_row(line: &DiffLine, plain: egui::Color32) -> (String, egui::Color32) {
    let (marker, color) = match line.kind {
        DiffLineKind::Same => ("  ", plain),
        DiffLineKind::Removed => ("- ", egui::Color32::LIGHT_RED),
        DiffLineKind::Added => ("+ ", egui::Color32::LIGHT_GREEN),
    };
    let (body, ending) = if let Some(body) = line.text.strip_suffix("\r\n") {
        (body, "  [CRLF]")
    } else if let Some(body) = line.text.strip_suffix('\n') {
        (body, "")
    } else {
        (line.text.as_str(), "  [no newline]")
    };
    let ending = if line.kind == DiffLineKind::Same {
        ""
    } else {
        ending
    };
    (format!("{marker}{}{ending}", visible(body)), color)
}

/// Spells out characters that would hide or reorder text, so the person sees what they accept.
fn visible(text: &str) -> String {
    text.chars()
        .map(|c| {
            let hidden = (c.is_control() && c != '\t')
                || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}')
                || matches!(c, '\u{2060}'..='\u{2069}' | '\u{feff}');
            if hidden {
                c.escape_unicode().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

fn state_label(state: &ChangeState) -> &'static str {
    match state {
        ChangeState::Pending => "waiting",
        ChangeState::Rejected => "rejected",
        ChangeState::Applied { .. } => "applied",
        ChangeState::Undone => "undone",
    }
}

#[cfg(test)]
mod tests;
