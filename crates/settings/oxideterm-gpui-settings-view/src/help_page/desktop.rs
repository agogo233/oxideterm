use super::*;
use crate::entity::SettingsWorkspaceEntity;
use gpui::Entity;

pub struct HelpPage<'a> {
    pub controls: SettingsControls<'a>,
    // The community toggle lives on the workspace entity; the page reads and
    // flips it through this handle when rendering the Help resources section.
    pub state: &'a Entity<SettingsWorkspaceEntity>,
    pub year: &'a str,
    pub dispatch: Rc<dyn Fn(HelpRequest, &mut App)>,
}

impl<'a> Deref for HelpPage<'a> {
    type Target = SettingsControls<'a>;

    fn deref(&self) -> &Self::Target {
        &self.controls
    }
}

impl HelpPage<'_> {
    pub fn render(&self, section: SettingsSectionId, cx: &App) -> AnyElement {
        let state = self.state.downgrade();
        let page = HelpPresentation {
            controls: self.controls.clone(),
            year: self.year,
            community_expanded: self.state.read(cx).help_community_expanded,
            toggle_community: Rc::new(move |cx| {
                let _ = state.update(cx, |state, cx| {
                    state.help_community_expanded = !state.help_community_expanded;
                    cx.notify();
                });
            }),
            dispatch: self.dispatch.clone(),
        };
        match section {
            SettingsSectionId::HelpVersion => page.help_version_card(cx),
            SettingsSectionId::HelpDiagnostics => page.help_diagnostics_card(true, cx),
            _ => page.section(section, cx),
        }
    }
}
