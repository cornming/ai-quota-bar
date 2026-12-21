# AI Quota Bar

在 Windows 工作列時鐘旁，一眼看到各家 AI 訂閱還剩多少額度。

![工作列上的 AI Quota Bar 與滑鼠提示](docs/screenshot.jpg)

HUD 風格面板：邊框與四角括號、LED 分段進度條、等寬數字。每家用自己 App 的圖示代表，右下角的狀態燈依最緊的額度變色。主題可選深色（霓虹青）、淺色（白底），預設跟隨系統的工作列顏色。每次查到新資料時，會有一道光澤從左掃到右。

- 支援 **Claude**（5 小時、每週）、**Codex**（依方案的 5 小時／每週／30 天）、**GitHub Copilot**（每月聊天、補全、進階請求）、**Antigravity**（5 小時、每週）、**Gemini**（[gemini.google.com/usage](https://gemini.google.com/usage) 的 5 小時、每週）。
- 直接讀各工具已經存好的登入資料，不用另外輸入帳號密碼或 API key。唯一會寫回的是 Claude 的登入檔（見下方「Claude 登入自動更新」），其他家只讀不寫；Gemini 則是透過獨立的 Chrome／Edge 瀏覽器設定檔（`%LOCALAPPDATA%\AiQuotaBar\gemini-profile`）保存登入狀態，平時由 WinHTTP 直接查用量並依 `Set-Cookie` 維持工作階段，無頭瀏覽器僅在啟動或重登入後離線讀取 Cookie；當 Google 短期工作階段 Cookie 過期（約 4 小時）時，才透過 Google 官方輕量 `RotateCookiesPage` 自動續期（每 30 分鐘最多一次），不需開啟 Gemini 網頁也不需手動重登。
- 單一 EXE（約 550 KB），沒有任何遙測；除了檢查 GitHub Releases 是否有新版本外，資料只送往各家官方伺服器。
- 內建自動檢查更新（啟動時與每 6 小時檢查一次 GitHub Releases），有新版本時可從右鍵選單或系統匣通知一鍵更新，下載後會驗證 SHA-256 校驗碼並自動重新啟動。
- 預設顯示「已用」百分比；右鍵選單勾「顯示剩餘百分比」可改成跟 Antigravity、Claude 網頁一樣顯示「還剩多少」，進度條也跟著改成剩餘量。
- 用量 75% 以上變琥珀色、90% 以上變紅（顯示剩餘時也是依已用程度變色）；資料過期時圖示轉灰、整塊淡化。
- 圖示在執行時從本機已安裝的 App 讀取（Claude、Codex、GitHub Copilot、Antigravity、Gemini 桌面版），程式本身不帶任何商標圖檔；找不到 App 時改顯示名稱文字。

## 使用方式

| 操作 | 效果 |
| --- | --- |
| 滑鼠移到上面 | 顯示每一個額度的詳細用量與重置時間 |
| 左鍵 | 立即更新（五家皆未設定時開啟「環境設定」精靈） |
| 右鍵 | 選單：立即更新、顯示／隱藏各家、Copilot 帳號、顯示在哪個螢幕、顯示剩餘百分比、小螢幕自動精簡、主題（跟隨系統／深色／淺色）、隱藏工作列小工具、環境設定…、檢查更新／更新到最新版、開啟 Claude／Gemini 用量頁面、登入 Gemini 帳號…、開啟 GitHub 專案頁面、開機時自動啟動、重新啟動、結束 |
| 系統匣圖示：左鍵 | 顯示／隱藏整個工作列小工具（隱藏後從這裡叫回來） |
| 系統匣圖示：右鍵 | 同一份選單 |

自動更新間隔：Claude 每 5 分鐘（它的用量 API 限流較嚴，Claude Code 自己也會查）；Codex、Copilot 每 2 分鐘；Antigravity 每 10 分鐘（每次要啟動 CLI）；Gemini 每 5 分鐘（平時走純 WinHTTP 請求並由回應的 `Set-Cookie` 維持工作階段，不會在無頭瀏覽器載入 Google 網頁）。

伺服器回「查詢太頻繁」（HTTP 429）時會自動放慢：等待時間每次加倍，最長 30 分鐘，期間點左鍵也不會再查；滑鼠提示會顯示下次自動重試的時間，數字淡化顯示上次的結果。

## 各家需要的登入與環境引導

若電腦上五家工具都還沒安裝或登入，啟動時會自動開啟一次內建的「環境設定」精靈；平時也可以隨時從右鍵選單「環境設定…」（或點工作列上的「點此設定 AI 環境」）叫出，查看各家偵測狀態，或複製官方指令／開啟官網。

在精靈裡點擊「安裝並登入」或「前往登入」時，會開啟可見的 PowerShell 視窗先列出將執行的官方指令，等您按 Enter 確認後才執行安裝與登入；視窗關閉後會自動重新偵測環境並顯示額度，不需要重開 AI Quota Bar。Gemini 則是直接開啟一個使用專屬設定檔的 Chrome／Edge 視窗前往 `https://gemini.google.com/usage` 登入（不影響您原本的瀏覽器），登入完成後關閉視窗就會自動檢查額度。

| 服務 | 讀取來源 | 沒有的話（官方安裝／登入） |
| --- | --- | --- |
| Claude | `%USERPROFILE%\.claude\.credentials.json`（Claude Code 登入訂閱帳號） | `irm https://claude.ai/install.ps1 \| iex`，再執行 `claude auth login` |
| Codex | `%USERPROFILE%\.codex\auth.json`（Codex 用 ChatGPT 帳號登入） | `irm https://chatgpt.com/codex/install.ps1 \| iex`，再執行 `codex login` |
| Copilot | `gh auth token`（GitHub CLI）；gh 登入多個帳號時，右鍵選單「Copilot 帳號」可選要顯示哪一個（例如個人或公司） | `winget install -e --id GitHub.cli`，再執行 `gh auth login --hostname github.com --web` |
| Antigravity | `%LOCALAPPDATA%\agy\bin\agy.exe -p /usage` | `irm https://antigravity.google/cli/install.ps1 \| iex`，再執行 `agy` 登入 |
| Gemini | 專屬設定檔 `%LOCALAPPDATA%\AiQuotaBar\gemini-profile`（僅離線從 `about:blank` 讀取 Cookie，平時以 WinHTTP 查詢 `gemini.google.com/usage`） | 從「環境設定」或右鍵選單點「登入 Gemini 帳號…」，在開啟的瀏覽器視窗完成 Google 登入後關閉視窗 |

找不到登入資料的那家不會出現在工作列上；若五家皆未設定，工作列會顯示「點此設定 AI 環境」。

## Claude 登入自動更新

Claude 的登入憑證約 8 小時就過期。快到期（剩 5 分鐘內）或被伺服器拒絕時，本程式會照 Claude Code 自己的流程換新 token 並寫回 `.credentials.json`，所以不開 Claude Code 數字也會持續更新：

- 先取得 Claude Code 用的同一組目錄鎖（`.claude\.oauth_refresh.lock` 與 `.claude.lock`）；Claude Code 正在換就不動，下次再試。
- 在鎖內重新讀檔，別人剛換過就直接沿用，不重複換。
- 只改 `claudeAiOauth` 裡的 token、到期時間與 scope，其他內容（MCP 登入等）原樣保留；先寫暫存檔再整個取代，失敗會重試，仍失敗就保留暫存檔。
- 換 token 被拒（refresh token 失效）時不動檔案，提示執行 `claude` 重新登入。
- 結束程式或登出時，會等進行中的更新做完。

## 已知限制

- 用的都是各家**非官方**的內部 API，廠商一改就可能失效。
- 查不到新資料時，數字會淡化；已過重置時間的數字改顯示「–」。
- Antigravity：若 CLI 沒把 `/usage` 當指令處理（會變成一般提問、消耗額度），程式會立刻停用 Antigravity，重開程式才會再試。
- 多螢幕時可從右鍵選單「顯示在」選擇掛在哪個螢幕的工作列（需開啟 Windows「在所有顯示器上顯示工作列」）；選的螢幕拔掉時自動回到主螢幕。副螢幕工作列沒有系統匣，會保留右側約 130 px 給時鐘，並避開其他已嵌在工作列上的小工具（即使跨過螢幕中線也能避讓不重疊）。
- 預設開啟「小螢幕自動精簡」：當只剩單螢幕或目前工作列邏輯寬度 ≤ 1600 px（例如 14 吋筆電螢幕）時，自動省略 LED 分段條並收緊間距以減少工作列佔寬；接回大螢幕時自動恢復完整版面，也可從右鍵選單手動開關。
- Windows 11 會把新的系統匣圖示收進「^」裡，想常駐顯示請到「設定 → 個人化 → 工作列 → 其他系統匣圖示」打開 ai-quota-bar。
- Windows 11 沒有正式的工作列小工具 API，這裡是把視窗嵌進工作列，Windows 大改版後可能需要調整。

## 開發

```powershell
cargo test
cargo build --release
.\target\release\ai-quota-bar.exe --dump quota.txt   # 查一次，把提示文字寫到檔案
```

`fixtures/` 是實際 API 回應（已去除帳號資訊），給解析測試用。

## 授權

[MIT](LICENSE)。Claude、Codex／OpenAI、GitHub Copilot、Antigravity 是各自公司的商標，本專案與它們無關，也未獲背書；圖示是執行時從使用者已安裝的 App 讀取，不隨程式散布。
