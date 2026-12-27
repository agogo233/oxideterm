use super::*;

impl WorkspaceApp {
    pub(in crate::workspace) fn pick_sftp_default_download_dir(&mut self, cx: &mut Context<Self>) {
        let selection = oxideterm_gpui_settings_view::entity::picker::pick_path(
            cx,
            self.i18n
                .t("settings_view.sftp.browse_default_download_dir"),
            true,
        );
        cx.spawn(async move |workspace, cx| {
            let Some(selected_directory) = selection.await else {
                return;
            };
            let directory = selected_directory.to_string_lossy().to_string();
            let _ = workspace.update(cx, |this, cx| {
                this.edit_settings(
                    |settings| {
                        settings.sftp.default_download_dir = Some(directory);
                    },
                    cx,
                );
            });
        })
        .detach();
    }
}
