//! Individual settings pages: Video, Audio, Hotkeys, Behaviour, and per-game configuration.

use super::form::game_title;
use super::picker::PickTarget;
use super::roi_picker::RoiField;
use super::widgets::{audio_source_field, compact_select, page_title, switch_field, text_field};
use super::{Editor, CLIPS_FOLDER, DELETE_GAME};
use crate::config::games;
use crate::config::settings as config;
use crate::detect::match_detect::MatchMode;
use crate::media::audio;
use cpui::{FileDialog, IconName, Ui};

enum AudioAction {
    RefreshMics,
    Pick(PickTarget),
    AddManual,
    Remove(usize),
}

impl Editor {
    pub(super) fn page_video(&mut self, ui: &mut Ui<'_>) {
        page_title(ui, "影像", "輸出高度會依遊戲畫面比例計算寬度，且不會放大。");
        let c = &mut self.draft.settings.cfg;
        ui.card().children(|ui| {
            ui.field("輸出高度")
                .description("540 較省資源，1080 較清晰。")
                .children(|ui| {
                    ui.number_input(&mut c.height, config::HEIGHT_RANGE)
                        .step(10);
                });
            ui.field("FPS")
                .description("建議 30 或 60。")
                .children(|ui| {
                    ui.number_input(&mut c.fps, config::FPS_RANGE);
                });
            ui.field("位元率 (kbps)")
                .description("720p60 約 6000–10000；540p30 約 3000–4000。")
                .children(|ui| {
                    ui.number_input(&mut c.bitrate_kbps, config::BITRATE_RANGE)
                        .step(100);
                });
            ui.field("緩衝秒數")
                .description("保留在記憶體中的秒數。")
                .children(|ui| {
                    ui.number_input(&mut c.buffer_secs, config::BUFFER_RANGE);
                });
        });
    }

    pub(super) fn page_audio(&mut self, ui: &mut Ui<'_>) {
        page_title(
            ui,
            "音訊",
            "預設錄製遊戲聲與麥克風，也可自行選擇麥克風裝置或新增其他應用程式的聲音。",
        );

        let mut mic_options: Vec<(String, String)> =
            std::iter::once((String::new(), "系統預設麥克風".into()))
                .chain(
                    self.mic_devices
                        .iter()
                        .map(|d| (d.id.clone(), d.name.clone())),
                )
                .collect();
        let saved_mic = self.draft.settings.cfg.audio.mic_device.trim();
        if !saved_mic.is_empty() && !mic_options.iter().any(|(id, _)| id == saved_mic) {
            mic_options.push((saved_mic.to_string(), "（已中斷連線的裝置）".into()));
        }

        let mut action: Option<AudioAction> = None;

        ui.card().children(|ui| {
            let a = &mut self.draft.settings.cfg.audio;
            audio_source_field(
                ui,
                "錄製遊戲聲",
                "音量 0.0 到 4.0。",
                &mut a.game,
                &mut a.game_gain,
                |_| {},
            );
            ui.separator();
            let mic_on = a.mic;
            audio_source_field(
                ui,
                "錄製麥克風",
                "音量 0.0 到 4.0。若指定的裝置未連線，錄影時會自動改用系統預設麥克風。",
                &mut a.mic,
                &mut a.mic_gain,
                |ui| {
                    if compact_select(
                        ui,
                        &mut a.mic_device,
                        &mic_options,
                        220.0,
                        !mic_on,
                        &mut self.mic_menu_gen,
                    ) {
                        action = Some(AudioAction::RefreshMics);
                    }
                },
            );
        });

        ui.card().children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.heading("額外音訊來源");
                ui.spacer();
                if ui
                    .button("選擇視窗新增")
                    .primary()
                    .icon(IconName::Monitor)
                    .clicked()
                {
                    action = Some(AudioAction::Pick(PickTarget::AddAudioSource));
                }
                if ui
                    .button("手動新增")
                    .outline()
                    .icon(IconName::Plus)
                    .clicked()
                {
                    action = Some(AudioAction::AddManual);
                }
            });
            ui.text("只錄指定應用程式的聲音（例如 Discord、Spotify、瀏覽器）；程式稍後開啟也會自動接上。")
                .muted()
                .text_sm();

            let sources = &mut self.draft.settings.cfg.audio.extra_sources;
            if sources.is_empty() {
                ui.text("尚未加入額外音訊來源。").muted().text_sm();
            } else {
                for (idx, (src, exe_edit)) in
                    sources.iter_mut().zip(&mut self.extra_audio_exes).enumerate()
                {
                    ui.separator();
                    let label = match src.name.trim() {
                        "" => format!("音訊來源 {}", idx + 1),
                        name => name.to_string(),
                    };
                    audio_source_field(ui, &label, "", &mut src.enabled, &mut src.gain, |ui| {
                        if ui
                            .button("從視窗選擇")
                            .icon(IconName::Monitor)
                            .outline()
                            .icon_only()
                            .tooltip("從開啟的視窗選擇應用程式")
                            .clicked()
                        {
                            action = Some(AudioAction::Pick(PickTarget::UpdateAudioSource(idx)));
                        }
                        if ui
                            .button("刪除")
                            .icon(IconName::Trash)
                            .danger()
                            .icon_only()
                            .tooltip("刪除此音訊來源")
                            .clicked()
                        {
                            action = Some(AudioAction::Remove(idx));
                        }
                    });
                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.column().w_fill().children(|ui| {
                            ui.field("名稱").children(|ui| {
                                ui.text_input(&mut src.name)
                                    .placeholder("例如 Discord、Spotify");
                            });
                        });
                        ui.column().w_fill().children(|ui| {
                            ui.field("exe 名稱").children(|ui| {
                                ui.text_input(exe_edit)
                                    .placeholder("逗號分隔，例如 Discord.exe");
                            });
                        });
                    });
                }
            }
        });

        ui.card().children(|ui| {
            let a = &mut self.draft.settings.cfg.audio;
            ui.field("AAC 位元率").children(|ui| {
                ui.segmented(&mut a.kbps).children(|group| {
                    for k in config::AUDIO_KBPS {
                        group.item(k, k.to_string());
                    }
                });
            });
            ui.field("影音偏移 (ms)")
                .description("正值會延後聲音，用來修正固定的影音偏差。")
                .children(|ui| {
                    ui.number_input(&mut a.offset_ms, config::OFFSET_RANGE);
                });
        });

        match action {
            Some(AudioAction::RefreshMics) => self.mic_devices = audio::list_mic_devices(),
            Some(AudioAction::Pick(target)) => self.open_window_picker(target),
            Some(AudioAction::AddManual) => self.add_manual_audio_source(),
            Some(AudioAction::Remove(idx)) => self.remove_audio_source(idx),
            None => {}
        }
    }

    pub(super) fn page_hotkeys(&mut self, ui: &mut Ui<'_>) {
        page_title(ui, "熱鍵", "僅支援 F1 到 F12。存檔鍵不可空白。");
        let save_keys: Vec<(u32, String)> = config::HOTKEY_RANGE
            .map(|n| (n, config::key_name(n)))
            .collect();
        let mut quit_keys = vec![(0, "（無）".into())];
        quit_keys.extend(save_keys.iter().cloned());
        ui.card().children(|ui| {
            ui.field("儲存片段").children(|ui| {
                ui.select(&mut self.draft.settings.save_key, &save_keys);
            });
            ui.field("離開程式")
                .description("空白表示不設定離開熱鍵。")
                .children(|ui| {
                    ui.select(&mut self.draft.settings.quit_key, &quit_keys);
                });
            if self.draft.settings.quit_key != 0
                && self.draft.settings.quit_key == self.draft.settings.save_key
            {
                ui.alert("存檔與離開不可使用同一個鍵。").danger();
            }
        });
    }

    pub(super) fn page_behaviour(&mut self, ui: &mut Ui<'_>) {
        page_title(ui, "行為", "資料夾、提示與優先權。");
        ui.card().children(|ui| {
            ui.field("Clips 資料夾")
                .description("相對路徑以程式所在資料夾為準。")
                .children(|ui| {
                    ui.row().gap(8).w_fill().children(|ui| {
                        ui.text_input(&mut self.clips_edit);
                        if ui.button("瀏覽…").outline().clicked() {
                            let start =
                                config::resolve_clips_dir(&self.clips_edit, &self.draft.base);
                            let mut dialog = FileDialog::open_folder().title("選擇 Clips 資料夾");
                            if start.is_dir() {
                                dialog = dialog.directory(start);
                            }
                            ui.show_file_dialog(CLIPS_FOLDER, dialog);
                        }
                    });
                });
            if let Some([path]) = ui.file_dialog_result(CLIPS_FOLDER) {
                self.clips_edit = path.to_string_lossy().into_owned();
            }
            switch_field(ui, &mut self.draft.settings.beep, "存檔時播放短嗶聲");
            switch_field(ui, &mut self.draft.settings.notify, "存檔時顯示系統匣通知");
            switch_field(
                ui,
                &mut self.draft.settings.below_normal,
                "降低程式優先權，讓遊戲優先使用 CPU",
            );
        });
        ui.card().children(|ui| {
            ui.field("GPU 優先權")
                .description("-7 到 7，預設 0（Windows 預設）。負值代表讓遊戲優先使用 GPU。")
                .children(|ui| {
                    ui.number_input(
                        &mut self.draft.settings.cfg.gpu_prio,
                        config::GPU_PRIO_RANGE,
                    );
                });
        });
    }

    pub(super) fn page_games(&mut self, ui: &mut Ui<'_>) {
        let title = match self.draft.games.get(self.selected) {
            Some(g) => match game_title(g) {
                "" => "遊戲設定".into(),
                name => name.to_string(),
            },
            None => "遊戲與整場錄影".into(),
        };
        page_title(
            ui,
            &title,
            "左側遊戲清單可拖曳調整順序，偵測時依序取第一個執行中的項目。",
        );
        if self.draft.games_locked {
            ui.alert("目前以 --exe 測試模式執行，遊戲清單由命令列決定，此頁僅供檢視。")
                .warning();
        }
        let locked = self.draft.games_locked;
        if self.draft.games.get(self.selected).is_none() {
            ui.card().gap(8).children(|ui| {
                ui.text("尚未加入任何遊戲。").muted();
                ui.row()
                    .gap(8)
                    .disabled(locked)
                    .children(|ui| self.draw_add_game_buttons(ui, false, false));
            });
            return;
        }

        ui.column().w_fill().gap(12).disabled(locked).children(|ui| {
            ui.card().children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let game = &mut self.draft.games[self.selected];
                    switch_field(ui, &mut game.enabled, "啟用這個遊戲");
                    ui.spacer();
                    if ui
                        .button("從開啟的視窗選擇…")
                        .outline()
                        .icon(IconName::Monitor)
                        .clicked()
                    {
                        self.open_window_picker(PickTarget::UpdateSelected);
                    }
                    if ui.button("刪除").danger().icon(IconName::Trash).clicked() {
                        ui.open_dialog(DELETE_GAME);
                    }
                });
                {
                    let game = &mut self.draft.games[self.selected];
                    text_field(ui, "id", "用於片段檔名。", &mut game.id);
                    text_field(ui, "名稱", "", &mut game.name);
                }
                text_field(ui, "exe 名稱", "逗號分隔，不分大小寫。", &mut self.form.exe);
            });

            ui.card().children(|ui| {
                let mode = {
                    let m = &mut self.draft.games[self.selected].match_record;
                    ui.heading("整場對局錄影");
                    switch_field(
                        ui,
                        &mut m.enabled,
                        "啟用整場對局錄影（大廳只保留緩衝，對局開始後將整場寫入 clips）",
                    );
                    ui.field("最長分鐘數")
                        .description(
                            "超過上限仍會自動存檔。預設 40 分鐘（8000 kbps 約每分鐘 60 MB）。",
                        )
                        .children(|ui| {
                            ui.number_input(&mut m.max_minutes, games::MAX_MINUTES_RANGE);
                        });
                    ui.field("偵測方式").children(|ui| {
                        ui.segmented(&mut m.mode).children(|group| {
                            group.item(MatchMode::Screen, "畫面辨識 (HUD / 文字)");
                            group.item(MatchMode::Window, "視窗開啟即整場");
                        });
                    });
                    m.mode
                };

                if mode == MatchMode::Window {
                    ui.text(
                        "適合大廳與對局分屬不同執行檔的遊戲（例如英雄聯盟 League of Legends.exe）：對局視窗出現即開始寫檔，視窗關閉即存檔，無須設定區域或關鍵字。",
                    )
                    .muted()
                    .text_sm();
                } else {
                    ui.text(
                        "可點擊各欄位的「框選區域」，在遊戲截圖或執行中畫面直接拖曳框選；也可手動輸入 x0, y0, x1, y1（0~1 比例），留空則掃描全畫面。",
                    )
                    .muted()
                    .text_sm();
                    let mut open_roi: Option<RoiField> = None;
                    let f = &mut self.form;
                    for (label, desc, value, roi_field) in [
                        (
                            "血條區域（選填）",
                            "偵測暗底上的白/紅橫向血條（例如 0.05, 0.90, 0.18, 0.95）。留空則改用下方開局關鍵字。",
                            &mut f.health_roi,
                            Some(RoiField::Health),
                        ),
                        (
                            "輔助 HUD 區域（選填）",
                            "例如右下角武器/技能列（0.80, 0.88, 0.95, 0.95），與血條同時出現才算進入對局。",
                            &mut f.hud_roi,
                            Some(RoiField::Hud),
                        ),
                        (
                            "開局關鍵字（選填）",
                            "逗號分隔。未設血條/HUD 區域時必填（例如 BUY PHASE, ROUND 1, 購買階段）。",
                            &mut f.start_words,
                            None,
                        ),
                        (
                            "開局辨識區域（選填）",
                            "多組以分號分隔；留空則掃描全畫面。",
                            &mut f.start_rois,
                            Some(RoiField::Start),
                        ),
                        (
                            "大廳關鍵字",
                            "出現時不開錄；對局中回到大廳則自動存檔（例如 play, 遊玩, 商店）。",
                            &mut f.lobby_words,
                            None,
                        ),
                        (
                            "大廳辨識區域（選填）",
                            "例如頂部選單列 0.20, 0.00, 0.80, 0.12；留空則掃描全畫面。",
                            &mut f.lobby_rois,
                            Some(RoiField::Lobby),
                        ),
                        (
                            "排除模式關鍵字（選填）",
                            "例如訓練場、靶場（firing range, practice, 訓練場），誤開錄時會自動捨棄暫存檔。",
                            &mut f.ignore_words,
                            None,
                        ),
                        (
                            "排除辨識區域（選填）",
                            "多組以分號分隔；留空則掃描全畫面。",
                            &mut f.ignore_rois,
                            Some(RoiField::Ignore),
                        ),
                        (
                            "觀戰關鍵字（選填）",
                            "陣亡進入觀戰時繼續錄到結算畫面（例如 spectating, 觀戰中）。",
                            &mut f.spectate_words,
                            None,
                        ),
                        (
                            "觀戰辨識區域（選填）",
                            "多組以分號分隔；留空則掃描全畫面。",
                            &mut f.spectate_rois,
                            Some(RoiField::Spectate),
                        ),
                        (
                            "結算關鍵字",
                            "出現時結束對局並存檔（例如 victory, defeat, champion, 勝利, 敗北）。",
                            &mut f.end_words,
                            None,
                        ),
                        (
                            "結算辨識區域（選填）",
                            "多組以分號分隔；留空則掃描全畫面。",
                            &mut f.end_rois,
                            Some(RoiField::End),
                        ),
                    ] {
                        if let Some(field) = roi_field {
                            ui.field(label).description(desc).children(|ui| {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.text_input(value).w_fill();
                                    if ui
                                        .button("框選區域")
                                        .outline()
                                        .icon(IconName::Crop)
                                        .clicked()
                                    {
                                        open_roi = Some(field);
                                    }
                                });
                            });
                        } else {
                            text_field(ui, label, desc, value);
                        }
                    }
                    if let Some(field) = open_roi {
                        self.open_roi_picker(ui, field);
                    }
                }
            });
        });
    }
}
