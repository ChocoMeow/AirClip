<img src="assets/icon.png" alt="AirClip" width="96" height="96" align="right">

# AirClip

AirClip 是一個 Windows 系統匣程式。它會等待 `games.toml` 裡列出的遊戲出現，把該遊戲視窗錄進記憶體環形緩衝；按下熱鍵後，把最近一段時間寫成 MP4。每個遊戲也可在設定視窗開啟「整場對局錄影」，在偵測到對局開始後把整場寫入磁碟。

預設行為：

- 輸出高度 720、60 FPS、H.264 CBR 8000 kbps，保留最近 60 秒
- 同時錄遊戲聲與預設麥克風，混成一條 AAC；可另外開啟 Discord 聲音
- 預設存檔熱鍵為 `F9`
- 路徑以執行檔所在資料夾為準，適合解壓後直接使用
- 整場對局錄影預設關閉（可對任意遊戲獨立開啟）

## 系統需求

- Windows 10 或 Windows 11
- 支援 Media Foundation 硬體 H.264 編碼的顯示卡與驅動
- Windows N 版本需先安裝 Media Feature Pack

程式以 DXGI 桌面複製擷取畫面，並以硬體 Media Foundation Transform 編碼。它不會注入、hook，也不會開啟具讀寫權限的遊戲行程控制代碼。

## 下載與執行

若 GitHub Releases 已提供建置結果，下載 `AirClip.exe`，放到可寫入的資料夾後執行即可。簽章與發行者資訊見 [Code signing policy](CODE_SIGNING.md)。

第一次執行時，若旁邊沒有設定檔，程式會寫入預設的 `config.toml` 與 `games.toml`。錄好的影片會放到 `clips` 資料夾。系統匣選單的「儲存診斷紀錄」會寫出 `airclip-report.txt`。

資料夾必須可寫。若程式放在 `Program Files` 這類位置，寫入設定或影片時會失敗。

### 使用方式

1. 啟動 `AirClip.exe`，確認系統匣出現圖示。
2. 開啟 `games.toml` 中已啟用的遊戲。
3. 遊戲開始被錄製後，按 `F9` 儲存最近緩衝的片段。
4. 需要改畫質、熱鍵、音訊或遊戲清單時，在系統匣按左鍵或選「設定...」，於設定視窗調整後按「儲存」。進階使用者仍可手改 `config.toml` / `games.toml`，再選「重新載入設定」。
5. 若要錄整場對局，在設定視窗的「遊戲」分頁點選該遊戲，開啟「啟用整場對局錄影」，並可直接在視窗內編輯偵測方式（畫面 HUD／文字辨識，或視窗開啟即整場）與關鍵字／區域，不需手動修改設定檔或重新編譯。

系統匣選單提供：目前狀態、立即儲存片段、暫停／繼續錄影、開啟 clips 資料夾、設定、重新載入設定、儲存診斷紀錄、離開。左鍵單擊圖示開啟設定，雙擊開啟 clips 資料夾。

同一資料夾同時只能執行一個實例。

若要移除 AirClip，先從系統匣選「離開」，再刪除整個程式資料夾。程式不會安裝系統服務或開機啟動項。

### 設定與整場錄影

一般調整請用設定視窗。`config.toml` 仍可手改解析度、FPS、位元率、緩衝秒數、音訊、熱鍵與行為。缺漏或無效的值會退回預設，並寫入紀錄。

在設定視窗的「遊戲」分頁（對應 `games.toml` 的 `[[game]]` 與 `[game.match_record]`），每個遊戲皆可獨立設定：

- 基本資訊：`id`（用於影片檔名）、顯示名稱、`exe` 行程名稱清單、是否啟用。
- 整場對局錄影：開啟後大廳仍只保留緩衝，對局開始才把整場寫成 `<id>_match_YYYYMMDD_HHMMSS.mp4`（預設最長 40 分鐘；`F9` 仍可隨時另存最近片段），支援兩種模式：
  - **畫面辨識（HUD / 文字）**：可用 0~1 畫面比例設定血條／輔助 HUD 像素區域（適用 1080p、1440p、4K）及開局、大廳、排除模式（如訓練場）、觀戰、結算的 OCR 關鍵字與區域；未填區域時會自動掃描縮圖全畫面。預設已內建 Apex Legends 的辨識規則。
  - **視窗開啟即整場**：適合大廳與對局分屬不同執行檔的遊戲（例如 `League of Legends.exe`），對局視窗出現即開始寫檔，關閉即存檔。

要支援任何新遊戲，直接在設定視窗點「選擇視窗新增」挑選開啟中的應用程式視窗（會顯示縮圖預覽並自動填入 `id`、名稱與 `.exe`，也可改用手動新增或調整規則），完全不需硬編碼或重新編譯。偵測時依清單順序取第一個正在執行的遊戲。

### 音訊說明

遊戲聲優先使用 process loopback，只收該遊戲行程樹的聲音。若系統不支援或啟動失敗，會改錄整個系統輸出，此時 Discord 等其他程式的聲音也會被錄進去。實際走哪一條路徑會寫在紀錄裡。

若要錄隊友語音，在設定視窗開啟「錄製 Discord 聲音」，或把 `config.toml` 的 `[audio] discord` 設為 `true`。程式會另外用 process loopback 只收 Discord（含 PTB / Canary）行程樹的聲音，再跟遊戲聲、麥克風混在一起。Discord 稍後才開啟也會自動接上。其他程式的聲音仍不會進入片段。

麥克風使用預設輸入裝置，可在設定視窗或 `config.toml` 關閉。

## 從原始碼建置

需要 [Rust](https://rustup.rs/) stable（Windows MSVC，需安裝 Visual Studio Build Tools 與 Windows SDK），會靜態連結 C runtime：

```powershell
cargo build --release
```

產出檔在 `target\release\AirClip.exe`。建置時會把 `assets/icon.ico` 嵌進 exe，Explorer 與捷徑會顯示這個圖示。

執行測試：

```powershell
cargo test
```

偵錯時可加上 `--console`，讓紀錄顯示在主控台。其他測試用參數可用 `AirClip.exe --console` 在參數錯誤時看到說明。

## 開發

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

推送到 `main` 或開啟 Pull Request 時，GitHub Actions 會在 Windows runner 上執行格式檢查、Clippy、測試與建置。

若要發佈執行檔，建立並推送 `v` 開頭的 tag，例如 `v0.1.0`。Release 工作流程會用 MSVC 建置 `AirClip.exe`，並把它附加到 GitHub Release。壓縮包只包含執行檔；設定檔會在第一次執行時自動產生。

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

完整政策、團隊角色與隱私說明見 [CODE_SIGNING.md](CODE_SIGNING.md)。

This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.

## 授權

本專案以 [Apache License 2.0](LICENSE) 授權。
