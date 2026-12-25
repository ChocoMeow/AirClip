<img src="assets/icon.png" alt="AirClip" width="96" height="96" align="right">

# AirClip

AirClip 是一個 Windows 系統匣程式。它會等待 `games.toml` 裡列出的遊戲出現，把該遊戲視窗錄進記憶體環形緩衝；按下熱鍵後，把最近一段時間寫成 MP4。若開啟 Apex 整場錄影，則會在辨識到對局開始後把整場寫入磁碟。

預設行為：

- 輸出高度 720、60 FPS、H.264 CBR 8000 kbps，保留最近 60 秒
- 同時錄遊戲聲與預設麥克風，混成一條 AAC；可另外開啟 Discord 聲音
- 預設存檔熱鍵為 `F9`
- 路徑以執行檔所在資料夾為準，適合解壓後直接使用
- Apex 整場錄影預設關閉

## 系統需求

- Windows 10 或 Windows 11
- 支援 Media Foundation 硬體 H.264 編碼的顯示卡與驅動
- Windows N 版本需先安裝 Media Feature Pack

程式以 Windows Graphics Capture 或 DXGI 桌面複製擷取畫面，並以硬體 Media Foundation Transform 編碼。它不會注入、hook，也不會開啟具讀寫權限的遊戲行程控制代碼。

## 下載與執行

若 GitHub Releases 已提供建置結果，下載 `AirClip.exe`，放到可寫入的資料夾後執行即可。簽章與發行者資訊見 [Code signing policy](CODE_SIGNING.md)。

第一次執行時，若旁邊沒有設定檔，程式會寫入預設的 `config.toml` 與 `games.toml`。錄好的影片會放到 `clips` 資料夾。系統匣選單的「儲存診斷紀錄」會寫出 `airclip-report.txt`。

資料夾必須可寫。若程式放在 `Program Files` 這類位置，寫入設定或影片時會失敗。

### 使用方式

1. 啟動 `AirClip.exe`，確認系統匣出現圖示。
2. 開啟 `games.toml` 中已啟用的遊戲。
3. 遊戲開始被錄製後，按 `F9` 儲存最近緩衝的片段。
4. 需要改畫質、熱鍵、音訊或遊戲清單時，在系統匣按左鍵或選「設定...」，於設定視窗調整後按「儲存」。進階使用者仍可手改 `config.toml` / `games.toml`，再選「重新載入設定」。
5. 若要錄 Apex 整場對局，在設定視窗開啟「對局開始後把整場寫入 clips」，或把 `config.toml` 的 `[apex] full_match` 設為 `true`。儲存後會套用到目前的 Apex 錄影。左下血條與右下武器 HUD 連續出現約 2 秒後開始寫檔；HUD 消失且出現結算、觀戰結束或回到大廳選單後存檔。

系統匣選單提供：目前狀態、立即儲存片段、暫停／繼續錄影、開啟 clips 資料夾、設定、重新載入設定、儲存診斷紀錄、離開。左鍵單擊圖示開啟設定，雙擊開啟 clips 資料夾。

同一資料夾同時只能執行一個實例。

若要移除 AirClip，先從系統匣選「離開」，再刪除整個程式資料夾。程式不會安裝系統服務或開機啟動項。

### 設定檔

一般調整請用設定視窗。`config.toml` 仍可手改解析度、FPS、位元率、緩衝秒數、音訊、熱鍵與行為。缺漏或無效的值會退回預設，並寫入紀錄。

`[apex]` 只影響 `games.toml` 裡 `id = "apex"` 的遊戲：

- `full_match`：設為 `true` 後，大廳仍只保留 60 秒緩衝；對局 HUD 出現後才把整場寫到 `clips`。檔名類似 `apex_match_YYYYMMDD_HHMMSS.mp4`。以預設 8000 kbps 計算，大約每分鐘 60 MB。在遊戲已開啟時打開此項，會重啟目前的 Apex 錄影並開始等待對局。
- `max_minutes`：結束畫面沒認出來時的上限，預設 40。關遊戲、暫停錄影或超過上限時，仍會把已錄內容存檔。訓練場若被誤判開局，確認後會丟棄暫存檔。

整場辨識以已擷取畫面的 HUD 像素為主：左下暗底血條（倒地變紅仍算在對戰中）與右下暗底武器列。大廳亮底選單或頂部「遊玩」還在時不會開錄。錄影中會持續看頂部大廳選單，回到大廳就存檔；血條消失後，才對局部畫面做 OCR，確認觀戰或結算。ROI 使用畫面寬高百分比，1080p、1440p、4K 都適用。訓練場會在 HUD 出現時用文字排除。漏判時可能晚開始、晚停止。`F9` 仍可另存最近 60 秒。

`games.toml` 每個 `[[game]]` 區塊包含：

- `id`：用於影片檔名
- `name`：顯示名稱
- `exe`：要監看的行程名稱清單
- `enabled`：設為 `false` 可忽略該項目

目前預設監看 Apex Legends 的 `r5apex_dx12.exe` 與 `r5apex.exe`。要支援其他遊戲，可在設定視窗新增，或手改 `games.toml`，不必重新編譯。偵測時依清單順序取第一個正在執行的遊戲。

### 音訊說明

遊戲聲優先使用 process loopback，只收該遊戲行程樹的聲音。若系統不支援或啟動失敗，會改錄整個系統輸出，此時 Discord 等其他程式的聲音也會被錄進去。實際走哪一條路徑會寫在紀錄裡。

若要錄隊友語音，在設定視窗開啟「錄製 Discord 聲音」，或把 `config.toml` 的 `[audio] discord` 設為 `true`。程式會另外用 process loopback 只收 Discord（含 PTB / Canary）行程樹的聲音，再跟遊戲聲、麥克風混在一起。Discord 稍後才開啟也會自動接上。其他程式的聲音仍不會進入片段。

麥克風使用預設輸入裝置，可在設定視窗或 `config.toml` 關閉。

Windows 10 無法關閉 Windows Graphics Capture 的黃色邊框，因此改用 DXGI 桌面複製擷取，遊戲畫面上不會出現黃框。Windows 11 仍使用 Graphics Capture，並關閉黃框。

## 從原始碼建置

需要 [Rust](https://rustup.rs/) stable。本專案可建置這兩個 Windows 目標：

- `x86_64-pc-windows-msvc`：需要 Visual Studio Build Tools 與 Windows SDK
- `x86_64-pc-windows-gnu`：需要 MinGW-w64，且連結器名稱需符合 `.cargo/config.toml` 的 `x86_64-w64-mingw32-gcc`

兩個目標都會靜態連結 C runtime。

```powershell
rustup target add x86_64-pc-windows-msvc
cargo build --release --target x86_64-pc-windows-msvc
```

產出檔在 `target\x86_64-pc-windows-msvc\release\AirClip.exe`。建置時會把 `assets/icon.ico` 嵌進 exe，Explorer 與捷徑會顯示這個圖示。

GNU 目標：

```powershell
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu
```

執行測試：

```powershell
cargo test --target x86_64-pc-windows-msvc
```

偵錯時可加上 `--console`，讓紀錄顯示在主控台。其他測試用參數可用 `AirClip.exe --console` 在參數錯誤時看到說明。

## 開發

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets --target x86_64-pc-windows-msvc -- -D warnings
cargo test --target x86_64-pc-windows-msvc
```

推送到 `main` 或開啟 Pull Request 時，GitHub Actions 會在 Windows runner 上分別用 MSVC 與 GNU 目標執行格式檢查、Clippy、測試與建置。

若要發佈執行檔，建立並推送 `v` 開頭的 tag，例如 `v0.1.0`。Release 工作流程會用 MSVC 建置 `AirClip.exe`，並把它附加到 GitHub Release。壓縮包只包含執行檔；設定檔會在第一次執行時自動產生。

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

完整政策、團隊角色與隱私說明見 [CODE_SIGNING.md](CODE_SIGNING.md)。

This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.

## 授權

本專案以 [Apache License 2.0](LICENSE) 授權。
