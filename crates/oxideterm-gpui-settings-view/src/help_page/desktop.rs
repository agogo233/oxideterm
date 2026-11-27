use super::*;

pub struct HelpPage<'a> {
    pub controls: SettingsControls<'a>,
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
        let page = HelpPresentation {
            controls: self.controls.clone(),
            year: self.year,
            dispatch: self.dispatch.clone(),
        };
        match section {
            SettingsSectionId::HelpVersion => page.help_version_card(cx),
            SettingsSectionId::HelpDiagnostics => page.help_diagnostics_card(true, cx),
            _ => page.section(section, cx),
        }
    }
}
