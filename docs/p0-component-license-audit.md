# P0 元件清單、授權查核與離線交付可行性報告

> **階段**：P0（元件組合與授權可行性閘門）  
> **對照章節**：專案執行計畫「里程碑與停止條件 — P0」及「先決條件與候選方案」  
> **查核日期**：2026-12-22  
> **目標平台**：macOS Apple Silicon（`arm64` / `aarch64`）  
> **階段邊界**：本報告僅涵蓋 P0 授權與元件可行性查核；**乾淨實體機斷網安裝、首次冷開機與實機遊戲驗證屬 P1 階段，不在 P0 驗證範圍內**。

---

## 1. 閘門結論（P0 Gate Verdict）

- **查核結果**：**無完整合格組合（P0 未通過，觸發停止條件）**。
- **處置方式**：依 P0 停止條件保留既有 Rust 原型（`src/main.rs`、`src/engine.rs`，既有單元測試維持全數通過），**不進入 P1**；不自行抽取 GMS、不重包第三方 App、不以事後連網下載或修改需求替代通過條件。
- **核心結構性阻塞**：
  1. **開源基礎層（Hypervisor / Emulator 開源原始碼 / QEMU / Cuttlefish / AOSP / ADB）**本身採 Apache-2.0、GPLv2、LGPL-2.1 或 MIT 等開源授權，於遵守各自授權義務（保留 `NOTICE`、GPLv2/LGPL-2.1 對應原始碼義務等）的前提下可免費使用與離線內含；但此層**不含 Google Play 商店與 Google Play 服務（GMS）**，且整套 macOS ARM64 組合之離線啟停與 ADB 能力尚未驗證。
  2. **專有服務層（Google Play 商店 `com.android.vending` 與 Google Play 服務 `com.google.android.gms`，合稱 GMS）**不屬 AOSP；Google 官方頁面明示 GMS 僅透過與 Google 之授權（*through a license/licence with Google*）提供，而透過 Android SDK 發布之 `google_apis_playstore` ARM64 映像受 `android-sdk-arm-dbt-license`（內含與 `android-sdk-license` 相同之 **§1.1、§3.1、§3.4、§3.5**）拘束，**未授權日常個人遊玩，亦禁止未獲授權之複製與再散佈**（除條款明文例外）。
  3. 目前 Apple Silicon macOS 上**尚未找到任何已證實同時滿足下列全部條件的免費組合**：(a) 免費日常個人遊玩、(b) 合法將引擎、ARM64 系統映像、官方 Google Play 商店與 Google Play Services 及 ADB 打包為單一離線安裝檔、(c) 首次安裝與開機不強制連網啟用或額外下載、(d) 提供公開介面控制啟停與 ADB。

---

## 2. 評估狀態、驗證邊界與核心授權分界

### 2.1 評估狀態標籤

| 狀態 | 定義 |
| --- | --- |
| **已證實** | 已由官方授權條款、官方儲存庫清單（XML manifest）或官方技術文件原文明確支持且符合該項條件。 |
| **明確不符** | 官方條款、授權範圍、技術架構或官方平台說明已明確禁止、排除或不滿足該項條件。 |
| **缺證** | 供應者未公開足夠的官方文件、條款明文、版本資訊或發佈雜湊，或該整套組合尚未實際驗證；在取得可核對證據前視為未通過。 |
| **不適用** | 該項目因平台不支援（例如僅支援 Windows）或屬底層非獨立執行元件，在 macOS Apple Silicon 上無對應控制能力可言。 |

### 2.2 自動化驗證範圍與須人工核對項目

- **自動化腳本（`scripts/verify_p0_sources.py`）僅驗證以下範圍**：
  1. 離線結構與精確欄位比對：逐筆解析 §3 結構化封包清冊與 §4 明細表，按欄位精確比對每個封包之檔名、版本、位元組大小、雜湊、授權 ID、來源清單 URL 與直接封包 URL（拒絕缺列、重複列與任何欄位錯配），並檢查必要來源引用完整性與公開隱私防洩漏。
  2. 連線必要來源閉環核對：僅針對白名單審核之官方來源發起請求，逐一驗證每個必要來源同時滿足「文件實際引用 + 有效 HTTP 200 回應 + 實際清單／雜湊／上下文條文原文核驗通過」。
  3. **不執行大型二進位下載驗算**：為避免下載數 GB 映像且避免拉取受限二進位，所有 `.zip` / `.dmg` / `.tar.xz` / `.sig` 直接封包連結於腳本中均明確列為「未下載驗證（避免下載大型映像）」。
  4. **不以關鍵詞命中當作法律授權證明**：腳本僅確認引用條文原文是否仍存在於官方頁面，**法律解釋、條款例外適用性與商業授權途徑皆須由人工／法務核對**。
- **須人工／法務核對清單**：
  - Android SDK 預編譯封包中開源與專有二進位之精確邊界（SDK §3.4 / §3.5 實際適用範圍）。
  - `android-sdk-arm-dbt-license` **§4.7** 原文針對 x86 主機執行 Arm Limited ISA 可執行檔之條文，在原生 Apple Silicon ARM64 主機上之法律適用性。
  - Google GMS 官方公開頁面未載明之具體授權合約名稱、是否僅有單一簽約途徑、個人開發者可否申請與授權費用。
  - BlueStacks 條款與 Genymotion 條款中「經權利人事先同意／書面許可」與「適用法律明示允許範圍」等例外之實際可行性。
  - Genymotion 免費版（Personal Use）禁用 `gmtool full commands` 後實際保留之 CLI 子指令邊界。
  - 官網對自動化存取回傳 HTTP 403 之供應者（如 LDPlayer）需由人工以瀏覽器確認現行平台支援與條款。

### 2.3 開源元件個別授權 vs. 專有 GMS 授權（依 SDK §3 精確區分）

| 層級 | 代表元件 | 官方條款與明文例外 | 對日常遊玩與單包離線內含之影響 |
| --- | --- | --- | --- |
| **開源元件層** | AOSP 核心系統（不含 GMS）、AOSP `adb`、Android Emulator 開源原始碼（QEMU / gfxstream）、獨立 QEMU、Cuttlefish、支援函式庫（如 `glib-2.0`） | 依 [Android SDK Terms §3.5](https://developer.android.com/studio/terms)：*「Use, reproduction and distribution of components of the SDK licensed under an open source software license are governed solely by the terms of that open source software license and not the License Agreement.」* 個別元件分別採 Apache-2.0（[AOSP Licenses](https://source.android.com/docs/setup/contribute/licenses)）、GPLv2 / LGPL-2.1（[QEMU License](https://www.qemu.org/license/)、`glib-2.0`）、MIT（Cuttlefish 部分工具）。 | 僅針對**確屬開源授權涵蓋之元件**，在完整履行對應義務（保留著作權聲明、`NOTICE`、GPLv2/LGPL-2.1 對應原始碼與重連結義務）後可免費使用與離線內含；但**此層不含 Google Play 商店與 Google Play 服務**。 |
| **專有 SDK 與 GMS 層** | 預編譯 SDK 專有部分、ARM64 `google_apis_playstore` 映像內專有元件、`com.android.vending`（Google Play 商店）、`com.google.android.gms`（Google Play 服務） | 1. [Android SDK Terms §3.1](https://developer.android.com/studio/terms)：僅授與開發相容 Android 實作之應用程式之有限授權（*solely to develop applications for compatible implementations of Android*）。<br>2. **§3.4（保留條款明文例外）**：不得作未明示許可之用途；**除適用第三方授權要求之範圍（*Except to the extent required by applicable third party licenses*）及備份目的（*except for backup purposes*）外**，不得複製、修改、改作、再散佈、反編譯、逆向工程、反組譯或建立衍生著作。<br>3. **`android-sdk-arm-dbt-license` §4.7（適用架構核實）**：Google `sys-img2-3.xml` 將此協議掛載於 `arm64-v8a` Google Play 映像，其中 §§1.1、3.1、3.4、3.5 與 `android-sdk-license` 相同；**§4.7 原文則明載其適用範圍為 x86 主機**（*「allows execution of ARM Instruction Set Architecture ("ISA") compliant executables for application development and debug only on x86 desktop, laptop, customer on-premise servers, and customer-procured cloud-based environments」*），**不可將 §4.7 之 x86 限制錯誤推論套用於原生 Apple Silicon ARM64 主機**（其於原生 ARM64 之效力屬**需人工／法務核對**）。<br>4. [Google Mobile Services 官方頁面（IE）](https://www.android.com/intl/en_ie/gms/) 與 [Android GMS 頁面](https://www.android.com/gms/)：明示 *「GMS is not part of AOSP. GMS is only available through a license/licence with Google」*；**官方公開頁面未載明具體合約名稱，亦未確立單一合約途徑**（特定合約途徑與條件屬**缺證**）。 | 專有 GMS 不適用 §3.5 開源豁免；SDK §3.1 未授權日常個人遊玩，§3.4（除上述備份與第三方授權例外）禁止複製與再散佈，且無公開免費 GMS 離線內含授權。 |

---

## 3. 官方封包結構化核對清單（單一核對基準）

> 下表收錄所有具備官方公開清單或官方下載頁雜湊之封包，供 `scripts/verify_p0_sources.py` 與 §4 明細表逐筆精確比對**封包代號、檔名、版本、位元組大小、雜湊、授權 ID 與官方來源連結**。  
> **三方版本關係明確分列**：
> - **原型階段實測參考映像**：API `37.0` rev `7`（原型階段參考版本；現行官方 XML 清單已推進至 rev `8`，清單中不再保留 rev `7` 封包與官方雜湊，故不列於下表現行清單核對列，另於 §4.1 單獨註記）。
> - **現行官方 XML 清單**：下表 `android-35` rev `9`、`android-37.0` rev `8`、`android-37.2` rev `8`、`android-35;default` rev `2`、`emulator` `37.3.10`、`platform-tools` `37.0.3`、`cmdline-tools;latest` `24.0`。
> - **既有原型程式預設值（`src/engine.rs` `DEFAULT_IMAGE`）**：`system-images;android-35;google_apis_playstore;arm64-v8a`（API `35`，對應現行清單 `arm64-v8a-35_r09.zip`）。

| 封包代號 | 檔名 | 版本 | 大小（bytes） | 雜湊 | 授權 ID | 官方來源連結 |
| --- | --- | --- | ---: | --- | --- | --- |
| `emulator` | `emulator-darwin_aarch64-16970787.zip` | `37.3.10` | `420,629,851` | `SHA-1: 3ec739595d44092e835f006d806dd380bc8d6dd7` | `android-sdk-license` | https://dl.google.com/android/repository/repository2-3.xml |
| `platform-tools` | `platform-tools_r37.0.3-darwin.zip` | `37.0.3` | `16,597,626` | `SHA-1: d48920e2650321710b4d15d3acd9e277d59cd55b` | `android-sdk-license` | https://dl.google.com/android/repository/repository2-3.xml |
| `cmdline-tools;latest` | `commandlinetools-mac_arm64-17093898_latest.zip` | `24.0` | `148,818,148` | `SHA-1: 5b48dd166df0f8c1fd468a2420f1b763df069a9c` | `android-sdk-license` | https://dl.google.com/android/repository/repository2-3.xml |
| `system-images;android-35;google_apis_playstore;arm64-v8a` | `arm64-v8a-35_r09.zip` | `35-r09` | `1,789,211,399` | `SHA-1: b01416bc0bca12a85295dad179f9b8a1cae3d1e6` | `android-sdk-arm-dbt-license` | https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml |
| `system-images;android-37.0;google_apis_playstore;arm64-v8a` | `arm64-v8a-37.0_r08.zip` | `37.0-r08` | `2,166,618,231` | `SHA-1: ac251e27178d78cffb0b7ee577d79643491a89a6` | `android-sdk-arm-dbt-license` | https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml |
| `system-images;android-37.2;google_apis_playstore;arm64-v8a` | `arm64-v8a-37.2_r08.zip` | `37.2-r08` | `2,326,003,186` | `SHA-1: b8a193f175c25f0bd2041380a23999ca66c182b5` | `android-sdk-arm-dbt-license` | https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml |
| `system-images;android-35;default;arm64-v8a` | `arm64-v8a-35_r02.zip` | `35-r02` | `769,099,654` | `SHA-1: 2026a06409db630b56711afdbffb457c1dbaed49` | `android-sdk-license` | https://dl.google.com/android/repository/sys-img/android/sys-img2-3.xml |
| `genymotion-desktop-macos` | `genymotion-3.12.0.dmg` | `3.12.0` | `缺證` | `SHA-256: 994c24a56cd66dfd78e142a16f26cabf600c30efe831fd7f1415d78c9977cd42` | `genymotion-terms` | https://www.genymotion.com/product-desktop/download/ |

---

## 4. 候選方案逐元件授權查核表

### 4.1 候選 A：Google Android SDK（引擎、支援函式庫、ADB、Command-line Tools、ARM64 系統映像與 Google Play 元件分列）

#### 候選 A 總評：**明確不符（觸發 P0 阻塞）**
- 支援工具與開源函式庫依 SDK §3.5 具開源授權路徑，但預編譯 `google_apis_playstore` ARM64 系統映像及內含之 Google Play 商店與 Google Play Services 屬專有元件，受 `android-sdk-arm-dbt-license` §§1.1、3.1、3.4 拘束（保留備份與第三方授權例外），**明確不符**「免費日常遊玩」與「單包離線內含」。

| 元件 | 版本／來源對照 | 供應者與官方來源 URL | 官方雜湊（Hash）與對應對象 | 適用條款、例外與官方連結 | 費用與義務 | 免費日常遊玩 | 單包離線內含（重散佈／打包） | 強制首次連網啟用 | 公開啟停（CLI）與 ADB 能力 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **引擎本體：Android Emulator（macOS arm64）** | 現行清單：`37.3.10`（BuildId `16970787`，stable） | Google LLC；清單：[repository2-3.xml](https://dl.google.com/android/repository/repository2-3.xml)；封包：`https://dl.google.com/android/repository/emulator-darwin_aarch64-16970787.zip`（未下載驗證）；原始碼：[external/qemu](https://android.googlesource.com/platform/external/qemu/) | `SHA-1: 3ec739595d44092e835f006d806dd380bc8d6dd7`（對象：`emulator-darwin_aarch64-16970787.zip`，`420,629,851` bytes） | 預編譯封包掛載 `android-sdk-license`（[Android SDK Terms](https://developer.android.com/studio/terms)）；依 **§3.5**，開源部分受各自開源授權拘束；§3.4 保留「適用第三方授權」與「備份」例外 | 免費；若從開源建置並散佈須履行 Apache-2.0 `NOTICE`、GPLv2 / LGPL-2.1 原始碼義務；直接重包未拆清專有部分之預編譯 SDK 仍受 §3.4 拘束 | **缺證**（預編譯 SDK 封包整體受 §3.1 限應用開發；自開源原始碼建置並分離專有元件則不限個人使用，須人工核對二進位邊界） | **缺證**（依 §3.5 須核實是否含非開源二進位並履行 GPLv2/LGPL-2.1 原始碼義務） | **已證實**（不強制首次連網；既有 AVD 可離線啟動） | **已證實**（官方 CLI `emulator -avd ...`、`-no-window`、`adb emu kill`，見 [Emulator CLI](https://developer.android.com/studio/run/emulator-commandline)） |
| **支援函式庫：Emulator 內附開源函式庫（QEMU / `gfxstream` / `glib-2.0` 等）** | 隨 `emulator` `37.3.10` 封包附帶（無獨立分拆版本清單） | Google / QEMU / GNOME 等上游開源專案；原始碼：[external/qemu](https://android.googlesource.com/platform/external/qemu/)；授權聲明列於官方封包 `NOTICE.txt` | **缺證**（無獨立於 `emulator-darwin_aarch64-16970787.zip` 之個別官方發佈雜湊） | 依 SDK **§3.5** 受各別開源授權拘束（含 Apache-2.0、GPLv2、LGPL-2.1 如 `glib-2.0`、BSD） | 免費；須保留對應著作權聲明與 `NOTICE`，並依 GPLv2 / LGPL-2.1 提供對應原始碼與動態連結／重連結相容性 | **已證實**（開源授權本身不限制個人用途） | **已證實**（於履行各開源授權義務且確認不含專有元件前提下） | **已證實**（不強制連網） | **不適用**（為底層執行支援函式庫） |
| **ADB：Android SDK Platform-Tools（macOS）** | 現行清單：`37.0.3`（stable） | Google LLC；清單：[repository2-3.xml](https://dl.google.com/android/repository/repository2-3.xml)；封包：`https://dl.google.com/android/repository/platform-tools_r37.0.3-darwin.zip`（未下載驗證）；原始碼：[packages/modules/adb](https://android.googlesource.com/platform/packages/modules/adb/) | `SHA-1: d48920e2650321710b4d15d3acd9e277d59cd55b`（對象：`platform-tools_r37.0.3-darwin.zip`，`16,597,626` bytes） | 預編譯封包掛載 `android-sdk-license`（[Android SDK Terms](https://developer.android.com/studio/terms)）；依 **§3.5**，AOSP `adb` 開源元件採 Apache-2.0（[AOSP Licenses](https://source.android.com/docs/setup/contribute/licenses)） | 免費；Apache-2.0 須保留授權全文、著作權聲明與 `NOTICE` | **已證實**（針對 Apache-2.0 開源 `adb`） | **已證實**（針對 Apache-2.0 開源 `adb` 並保留 `NOTICE`；不含專有 SDK 元件） | **已證實**（不強制連網） | **已證實**（官方 ADB 協定與 CLI，見 [ADB 文件](https://developer.android.com/tools/adb)） |
| **輔助工具：Command-line Tools（`sdkmanager` / `avdmanager`）** | 現行清單：`24.0`（macOS arm64） | Google LLC；清單：[repository2-3.xml](https://dl.google.com/android/repository/repository2-3.xml)；封包：`https://dl.google.com/android/repository/commandlinetools-mac_arm64-17093898_latest.zip`（未下載驗證） | `SHA-1: 5b48dd166df0f8c1fd468a2420f1b763df069a9c`（對象：`commandlinetools-mac_arm64-17093898_latest.zip`，`148,818,148` bytes） | `android-sdk-license`（[Android SDK Terms](https://developer.android.com/studio/terms)）；開源模組依 §3.5 受 Apache-2.0 等開源條款拘束；§3.4 保留備份與第三方授權例外 | 免費；須保留聲明與 `NOTICE`；`sdkmanager` 下載套件仰賴網路 | **明確不符**（預編譯 SDK 工具受 §3.1 限應用開發） | **明確不符**（預編譯 SDK 封包受 §3.4 限制；且離線單包不應仰賴執行期下載） | **明確不符**（`sdkmanager` 拉取套件需連網；`avdmanager` 針對既有映像可離線運作） | **已證實**（公開 CLI 管理 AVD，見 [Managing AVDs](https://developer.android.com/studio/run/managing-avds)） |
| **ARM64 系統映像（原型參考版本）** | **原型階段實測參考**：API `37.0` rev `7`（註：不在現行官方 XML 清單內；現行清單已更新為 rev `8`） | Google LLC；現行清單：[google_apis_playstore/sys-img2-3.xml](https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml)（現行僅列 rev `8`） | **缺證**（現行官方 XML 清單已不列 rev `7` 封包與官方雜湊） | 屬同系列 `google_apis_playstore` 映像，受 `android-sdk-arm-dbt-license` §§1.1、3.1、3.4、3.5 拘束（§4.7 原文針對 x86 主機，見 §2.3） | 同現行清單映像（免費但受 SDK 開發用途與再散佈限制） | **明確不符**（SDK §3.1 限應用開發） | **明確不符**（SDK §3.4 禁複製／再散佈，且內含專有 GMS 不適用 §3.5） | **缺證**（rev `7` 已不在現行清單，乾淨機離線驗證屬 P1） | **已證實**（配合 Emulator CLI 與 ADB 運作） |
| **ARM64 系統映像（程式預設 `DEFAULT_IMAGE` / 現行清單 API 35）** | **程式預設（`src/engine.rs`）**：API `35`；**現行清單**：`35-r09` | Google LLC；清單：[google_apis_playstore/sys-img2-3.xml](https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml)；封包：`https://dl.google.com/android/repository/sys-img/google_apis_playstore/arm64-v8a-35_r09.zip`（未下載驗證） | `SHA-1: b01416bc0bca12a85295dad179f9b8a1cae3d1e6`（對象：`arm64-v8a-35_r09.zip`，`1,789,211,399` bytes） | `android-sdk-arm-dbt-license`（見官方 `sys-img2-3.xml` 與 [Android SDK Terms](https://developer.android.com/studio/terms)）：§§1.1、3.1、3.4（保留備份與第三方授權例外）、3.5；**§4.7 原文適用架構為 x86 主機，原生 ARM64 適用性需人工核對** | 免費；須保留權利聲明（§3.8），禁止未經授權再散佈 | **明確不符**（§3.1 僅授權開發相容 Android 應用，未授權日常遊玩） | **明確不符**（§3.4 禁止複製與再散佈；內含專有 GMS 不適用 §3.5 開源豁免） | **缺證**（未於 P0 執行乾淨機斷網冷開機實測；該實測屬 P1） | **已證實**（配合 Emulator CLI 與 ADB 運作） |
| **ARM64 系統映像（現行清單 API 37.0）** | **現行清單**：`37.0-r08` | Google LLC；清單：[google_apis_playstore/sys-img2-3.xml](https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml)；封包：`https://dl.google.com/android/repository/sys-img/google_apis_playstore/arm64-v8a-37.0_r08.zip`（未下載驗證） | `SHA-1: ac251e27178d78cffb0b7ee577d79643491a89a6`（對象：`arm64-v8a-37.0_r08.zip`，`2,166,618,231` bytes） | `android-sdk-arm-dbt-license`（同上：§§1.1、3.1、3.4、3.5；§4.7 原文針對 x86 主機） | 同上 | **明確不符**（§3.1 限應用開發） | **明確不符**（§3.4 禁複製／再散佈） | **缺證**（乾淨機斷網實測屬 P1） | **已證實**（配合 Emulator CLI 與 ADB 運作） |
| **ARM64 系統映像（現行清單 API 37.2）** | **現行清單**：`37.2-r08`（最新穩定版） | Google LLC；清單：[google_apis_playstore/sys-img2-3.xml](https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml)；封包：`https://dl.google.com/android/repository/sys-img/google_apis_playstore/arm64-v8a-37.2_r08.zip`（未下載驗證） | `SHA-1: b8a193f175c25f0bd2041380a23999ca66c182b5`（對象：`arm64-v8a-37.2_r08.zip`，`2,326,003,186` bytes） | `android-sdk-arm-dbt-license`（同上：§§1.1、3.1、3.4、3.5；§4.7 原文針對 x86 主機） | 同上 | **明確不符**（§3.1 限應用開發） | **明確不符**（§3.4 禁複製／再散佈） | **缺證**（乾淨機斷網實測屬 P1） | **已證實**（配合 Emulator CLI 與 ADB 運作） |
| **Play 元件 1：Google Play 商店（`com.android.vending`）** | 隨上述 `google_apis_playstore` 映像預載（無獨立公開版本表） | Google LLC；官方說明：[Android GMS (IE)](https://www.android.com/intl/en_ie/gms/)、[Android GMS](https://www.android.com/gms/)、[Managing AVDs](https://developer.android.com/studio/run/managing-avds) | **缺證**（無獨立公開封包與獨立官方雜湊；封裝於受限系統映像內） | Google 專有軟體，不屬 AOSP；官方 GMS 頁說明須另獲 Google 授權（未揭露唯一合約途徑）；於 SDK 映像內受 `android-sdk-arm-dbt-license` §§1.1、3.1、3.4 拘束 | 無公開免費再散佈授權；具體商業授權途徑與費用於公開頁面**缺證**；嚴禁自行抽取 | **明確不符**（SDK 內附商店僅限開發測試，無公開授權供個人重包作日常遊玩） | **明確不符**（專有軟體不適用 §3.5；§3.4 禁止再散佈且無 Google 授權） | **缺證**（套件於映像離線環境之首次啟動狀態屬 P1 實測；實際登入與下載 App 需連網） | **已證實**（可由 `adb shell pm` / `monkey` 查驗與啟動） |
| **Play 元件 2：Google Play 服務（`com.google.android.gms`）** | 隨上述 `google_apis_playstore` 映像預載（無獨立公開版本表） | Google LLC；官方說明：[Android GMS (IE)](https://www.android.com/intl/en_ie/gms/)、[Android GMS](https://www.android.com/gms/) | **缺證**（無獨立公開封包與獨立官方雜湊；封裝於受限系統映像內） | 同上（Google 專有軟體，不屬 AOSP；須另獲 Google 授權；於 SDK 映像內受 §§1.1、3.1、3.4 拘束） | 同上（嚴禁自行抽取或以非官方套件替代） | **明確不符**（同上） | **明確不符**（同上） | **缺證**（乾淨機離線冷開機行為屬 P1 實測） | **已證實**（可由 `adb shell pm` 查驗套件狀態） |

---

### 4.2 候選 B：開源虛擬化元件（QEMU / Cuttlefish / Apple Virtualization.framework 分列）+ AOSP ARM64 + AOSP ADB

#### 候選 B 總評：**明確不符（缺少合法 Google Play / GMS 來源，且整套 macOS ARM64 組合啟停與 ADB 缺證）**
- 以下將三種底層虛擬化 backend、AOSP 映像、AOSP ADB 與 GMS 缺口**各自獨立列示**，並**明確區分「各 backend 自身的公開控制介面」與「整套 macOS ARM64 組合實際能否離線啟停及使用 ADB」**：在 P0 階段未建置亦未實測這組 macOS ARM64 組合，故整套組合之離線啟停與 ADB 能力均誠實標示為 **缺證**。

| 元件 | 版本 | 供應者與官方來源 URL | 官方雜湊（Hash）與對應對象 | 適用條款、例外與官方連結 | 費用與義務 | 免費日常遊玩 | 單包離線內含（重散佈／打包） | 強制首次連網啟用 | Backend 公開介面 vs. 整套 macOS ARM64 離線啟停與 ADB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **Backend B1：QEMU（含 Apple HVF）** | `11.2.0`（最新穩定原始碼） | QEMU Project；下載頁：[qemu.org/download](https://www.qemu.org/download/)；封包：`https://download.qemu.org/qemu-11.2.0.tar.xz`（未下載驗證） | **缺證**（官方未發佈獨立 `SHA256SUMS`，改以 PGP 簽章檔 `https://download.qemu.org/qemu-11.2.0.tar.xz.sig` 驗證 `qemu-11.2.0.tar.xz`，未下載驗證） | GPLv2 為主，部分模組採 LGPL-2.1 / BSD / MIT（[QEMU License](https://www.qemu.org/license/)） | 免費；散佈二進位須履行 GPLv2 / LGPL-2.1 對應原始碼提供義務與完整授權宣告 | **已證實**（GPLv2 / LGPL-2.1 不限制個人使用用途） | **已證實**（遵守 GPLv2 / LGPL-2.1 原始碼義務下允許離線內含） | **缺證**（QEMU 本體不強制連網，但整套 macOS ARM64 Android 組合未實測離線啟動） | **缺證**（Backend 公開介面已證實：QEMU 具 CLI / QMP；但整套 macOS ARM64 Android 組合之離線啟停與 ADB 整合未實測驗證） |
| **Backend B2：Android Cuttlefish** | `main`（主線原始碼；無官方 macOS arm64 預編譯發佈版） | Google / AOSP；文件：[Cuttlefish Docs](https://source.android.com/docs/devices/cuttlefish)；原始碼：[google/android-cuttlefish](https://github.com/google/android-cuttlefish) | **缺證**（官方未發佈 macOS arm64 獨立預編譯封包與雜湊） | Apache-2.0（AOSP 主體）與 MIT（部分 host installer 工具，見官方儲存庫 `LICENSE`） | 免費；須保留著作權聲明、授權條文與 `NOTICE`；官方主線以 Linux 為主，macOS 移植與長期維護成本須另行承擔 | **已證實**（Apache-2.0 / MIT 不限制個人用途） | **已證實**（開源授權允許離線內含，唯需自行建置與維護 macOS 目標） | **缺證**（官方未提供 macOS arm64 預編譯發佈版，整套組合離線冷開機未驗證） | **缺證**（Backend 公開介面：官方 Linux 主線記載 `launch_cvd` / `stop_cvd` 與 ADB；但 macOS ARM64 整套組合之離線啟停與 ADB 未實測驗證） |
| **Backend B3：Apple Virtualization.framework** | 隨宿主 macOS 版本內建 | Apple Inc.；官方文件：[Apple Virtualization](https://developer.apple.com/documentation/virtualization) | **不適用**（macOS 系統內建框架，無獨立散佈檔案或雜湊） | Apple macOS / Xcode SDK 條款；使用 `com.apple.security.virtualization` entitlement 須符合 macOS 程式碼簽章規範 | 框架本身免費；若需簽章／公證散佈涉及 Apple Developer Program 規定與費用，且須另行提供 Android guest 核心與虛擬裝置驅動 | **已證實**（宿主系統原生框架可供本機執行） | **已證實**（宿主 macOS 內建，無需重包框架本體） | **缺證**（框架本身無連網依賴，但整套 Android guest 離線啟動未建置驗證） | **缺證**（Backend 公開介面已證實：提供公開 Swift / Obj-C API；但尚未實作或驗證 Android guest 啟停封裝與 ADB 通道） |
| **ARM64 系統映像：AOSP（純開源，不含 GMS）** | 現行清單：`35-r02`（`system-images;android-35;default;arm64-v8a`）；或自建純 AOSP | AOSP：[AOSP Licenses](https://source.android.com/docs/setup/contribute/licenses)；預編譯清單：[sys-img/android/sys-img2-3.xml](https://dl.google.com/android/repository/sys-img/android/sys-img2-3.xml)；封包：`https://dl.google.com/android/repository/sys-img/android/arm64-v8a-35_r02.zip`（未下載驗證） | `SHA-1: 2026a06409db630b56711afdbffb457c1dbaed49`（對象：`arm64-v8a-35_r02.zip`，`769,099,654` bytes）；自建 AOSP 則依建置產物計算 | 自建純 AOSP：Apache-2.0（使用者空間）+ GPLv2（Linux kernel）。Google 預編譯封包掛載 `android-sdk-license`（仍須區分 §3.5 開源範圍） | 免費；自建 AOSP 須履行 Apache-2.0 `NOTICE` 與 Linux kernel GPLv2 原始碼義務 | **已證實**（僅限自建純 AOSP；Google 預編譯 SDK 封包則受 §3.1 限制） | **已證實**（僅限自建純 AOSP 並履行開源義務） | **缺證**（未於 P0 實測自建純 AOSP 搭配上述 backend 之 macOS ARM64 離線開機） | **缺證**（AOSP 含標準 `adbd`，但整套 macOS ARM64 組合未驗證離線啟停與 ADB） |
| **ADB：AOSP `adb`（自開源建置）** | 對應 AOSP 主線原始碼版本 | AOSP：[packages/modules/adb](https://android.googlesource.com/platform/packages/modules/adb/) | **缺證**（自原始碼建置無單一跨版本固定發佈雜湊） | Apache-2.0（[AOSP Licenses](https://source.android.com/docs/setup/contribute/licenses)） | 免費；保留著作權聲明與 `NOTICE` | **已證實** | **已證實** | **已證實**（CLI 工具本體無連網啟用依賴） | **已證實**（標準 ADB 客戶端介面；整套 VM 連線仍視組合驗證而定） |
| **Google Play 商店與 Google Play Services（GMS 缺口）** | **無合法開源版本** | Google LLC；官方說明：[Android GMS (IE)](https://www.android.com/intl/en_ie/gms/)、[Android GMS](https://www.android.com/gms/) | **無**（非開源，無公開合法可內含封包） | 專有閉源；官方頁面明載 GMS 不屬 AOSP，須另獲 Google 授權（未確立唯一合約途徑，具體合約條件**缺證**） | 無法自開源管道取得免費合法授權；嚴禁自行抽取 GMS 或以非官方套件替代 | **明確不符**（AOSP 不含 GMS 且無公開授權來源） | **明確不符**（無 GMS 合法再散佈權） | **明確不符**（缺少合法元件本體） | **不適用**（缺少元件本體） |

---

### 4.3 候選 C：BlueStacks（分列 BlueStacks Air 與 BlueStacks Desktop）

#### 候選 C 總評：**明確不符（觸發 P0 阻塞）**
- **使用費用與重散布權利嚴格分開判斷**：
  - **使用費用**：[BlueStacks Air 官方 FAQ](https://www.bluestacks.com/mac) 明確載明 *「Is BlueStacks Air Free for Mac users? Yes, it's completely free.」*，證實原版 BlueStacks Air 供 Mac 使用者免費使用。
  - **重散布權利**：依據 [BlueStacks Terms of Use](https://www.bluestacks.com/terms-and-privacy.html)，服務僅限使用者本人內部、個人、非商業使用（*for your own internal, personal, non-commercial use*），且明文禁止就非屬使用者自有之內容進行複製、重製、修改、散佈、授權或逆向工程——**保留條款明文例外：「取得該內容權利人事先同意（without the prior consent of the owner of that Content）」及「屬使用者自有內容」**。在未取得 BlueStacks 事前同意前，不可合法納入自製單一離線安裝包。
- **BlueStacks Air** 與 **BlueStacks Desktop** 為兩套獨立產品線，功能、Android 版本與 ADB 記載各自不同，不可混用，以下分列核對：

| 候選產品 | 版本與官方來源 URL | 官方雜湊（Hash）與對應對象 | 適用條款與明文例外 | 費用與義務（使用費用依據） | 免費日常遊玩（使用費用） | 單包離線內含（重散布權利） | 首次啟用與離線能力 | 公開啟停（CLI）與 ADB 能力 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **候選 C1：BlueStacks Air（macOS Apple Silicon）** | 滾動發佈（官網未列固定版號與獨立元件版本表）；官方來源：[BlueStacks Air 官方 FAQ](https://www.bluestacks.com/mac)、[BlueStacks Air on Mac](https://support.bluestacks.com/hc/en-us/articles/32272892398093-How-to-install-and-play-games-with-BlueStacks-Air-on-Mac) | **缺證**（官網與支援文件未公開 `.pkg` 安裝檔之 SHA-256 / SHA-1 雜湊） | [BlueStacks Terms of Use](https://www.bluestacks.com/terms-and-privacy.html)：限個人非商業自用；禁止複製、修改、散佈、授權或逆向工程非自有內容（**明文例外**：取得內容所有者事前同意、或屬使用者自有內容） | 依 [BlueStacks Air 官方 FAQ](https://www.bluestacks.com/mac) 明載對 Mac 使用者完全免費（*「Is BlueStacks Air Free for Mac users? Yes, it's completely free.」*）；須遵守 Terms 個人非商業與反逆向條款 | **已證實**（使用費用：依官方 FAQ 明確免費供 Mac 個人使用） | **明確不符**（重散布權利：除獲內容所有者事前同意例外外，Terms 禁止複製、散佈與授權軟體，不可重包離線散佈） | **缺證**（官方文件未載明安裝後首次冷開機是否完全免連網，且遊戲取得步驟經由線上 Store） | **缺證**（官方 BlueStacks Air FAQ 與支援頁未記載 ADB 啟用方式或公開 CLI 啟停介面） |
| **候選 C2：BlueStacks Desktop（macOS）** | Android 16 桌面環境（具體軟體版號未列）；官方說明：[BlueStacks Desktop on Mac](https://support.bluestacks.com/hc/en-us/articles/50334359047949-BlueStacks-Desktop-on-Mac) | **缺證**（官方支援頁未公開安裝檔 SHA-256 / SHA-1 雜湊） | 同上 [BlueStacks Terms of Use](https://www.bluestacks.com/terms-and-privacy.html)（保留「內容所有者事前同意」與「自有內容」例外） | 官方 Desktop 支援頁未載明收費或長期免費規格，使用費用標示為**缺證** | **缺證**（該頁聚焦 Android 16 多視窗與 AI agent 工作流，未載明免費日常遊戲授權細節） | **明確不符**（除獲事前同意例外外，Terms 禁止複製與再散佈） | **缺證**（官方頁未承諾完全離線安裝與首次冷開機） | **缺證**（**ADB 能力已證實**：官方頁明載 *「ADB (Android Debug Bridge) is disabled by default. If your workflow requires ADB, you can enable it in the available settings」*；但**公開 CLI 生命週期啟停介面缺證**） |

---

### 4.4 候選 D：Genymotion Desktop（macOS Apple Silicon）

#### 候選 D 總評：**明確不符（觸發 P0 阻塞）**
- **首次啟用**、**授權金鑰 15 天離線複驗**與**免費版 CLI 限制**分別依各自官方文件核實：
  1. **首次啟用強制連網登入**：依 [Genymotion Quickstart — Sign in](https://docs.genymotion.com/quickstart/desktop_install/#sign-in)，原文載明 *「At first start, Genymotion Desktop will require you to log in」*，且須透過帳號下載虛擬裝置映像。
  2. **15 天離線複驗（限授權金鑰情境）**：依 [Genymotion License Guide](https://docs.genymotion.com/usage/desktop/license_registration/)，原文載明 *「Genymotion Desktop automatically connects to your user account to check the validity of the license key. If you are off-line, you need to connect it to the Internet after 15 days.」*——此條文**明確限定於授權金鑰（license key）驗證情境**，不單獨證明首次啟用條件，亦不泛化至所有模式。
  3. **免費版未含完整 GMTool 指令**：依 [Genymotion 下載頁 Personal Use - Free](https://www.genymotion.com/product-desktop/download/)，原文明載 *「The following features are not available in personal use mode: ... gmtool full commands」*；因此免費版之公開 CLI 啟停與完整自動化能力標示為 **缺證**。
  4. **預設不含 Google Play / GMS**：依 [Genymotion Open GApps 文件](https://docs.genymotion.com/features/opengapps/)，原文載明 *「for Intellectual Property reasons, Google Apps (Gmail, Drive, Calendar...) and Google Play services are not included in Genymotion virtual devices by default」*，需另行下載刷入第三方 Open GApps。

| 元件 | 版本 | 供應者與官方來源 URL | 官方雜湊（Hash）與對應對象 | 適用條款、例外與官方連結 | 費用與義務（個人免費資格） | 免費日常遊玩（使用費用） | 單包離線內含（重散布權利） | 首次啟用與離線複驗 | 公開啟停（CLI）與 ADB 能力 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **引擎與管理器：Genymotion Desktop（macOS）** | `3.12.0`（註：官方快速入門註明 Apple Silicon 須啟用 Rosetta） | Genymobile SAS；下載頁：[Genymotion Download](https://www.genymotion.com/product-desktop/download/)；封包：`https://dl.genymotion.com/releases/genymotion-3.12.0/genymotion-3.12.0.dmg`（未下載驗證） | `SHA-256: 994c24a56cd66dfd78e142a16f26cabf600c30efe831fd7f1415d78c9977cd42`（對象：`genymotion-3.12.0.dmg`，來自官方下載頁 macOS 卡片） | [Genymotion Terms and Conditions](https://www.genymotion.com/legal-terms-and-conditions/)：保留所有未明示授予之權利；禁止複製、反編譯、逆向工程與未經授權共用帳號（**明文例外**：*「except to the extent expressly permitted by applicable law, without Genymobile's prior written consent」*） | 官方 [Genymotion Download](https://www.genymotion.com/product-desktop/download/) 與 [Quickstart](https://docs.genymotion.com/quickstart/desktop_install/) 記載提供 *Personal Use - Free*（個人非商業免費版，無技術支援且停用多項功能，含 `gmtool full commands`） | **缺證**（Personal Use 免費版限個人非商業用途且功能受限，條款長期免費存續與細則須人工核對） | **明確不符**（除適用法律明示允許或經 Genymobile 事前書面同意外，禁止複製與再散佈） | **明確不符**（1. 首次啟用依 [Quickstart #sign-in](https://docs.genymotion.com/quickstart/desktop_install/#sign-in) 強制登入帳號；2. [License Guide](https://docs.genymotion.com/usage/desktop/license_registration/) 另有**限授權金鑰情境**之 15 天離線複驗要求） | **缺證**（[GMTool 文件](https://docs.genymotion.com/tools/desktop/gmtool/)雖列 `gmtool admin start/stop` 與 ADB serial，但 [下載頁](https://www.genymotion.com/product-desktop/download/)明載免費版禁用 `gmtool full commands`，官方未逐項列明免費版保留之啟停子指令） |
| **Android 系統映像 + Google Play / GMS** | 經帳號線上目錄下載 OVA + 第三方 Open GApps | Genymobile SAS（OS 映像）；Open GApps（第三方）；文件：[Genymotion Open GApps](https://docs.genymotion.com/features/opengapps/) | **缺證**（無靜態離線映像與合法 GMS 封包雜湊） | 官方明確排除內建 Google Apps 與 Google Play Services（*for Intellectual Property reasons... not included by default*），安裝 Open GApps 聲明 `USE AT YOUR OWN RISK!` | 免費但明確免責；Open GApps 非 Google 官方授權之 GMS 散佈管道 | **明確不符**（無官方授權 GMS 來源） | **明確不符**（預設不含 GMS，且嚴禁以非官方 Open GApps 或事後下載替代） | **明確不符**（建立裝置下載 OVA 映像與安裝 Open GApps 均依賴網路） | **缺證**（免費版未驗證搭配整套啟停與 ADB 流程） |

---

### 4.5 候選 E：其他市面方案逐一獨立核對（MuMuPlayer Pro / Google Play Games on PC / NoxPlayer / LDPlayer）

> 以下四款產品**各自獨立核實**平台相容性、使用費用、重散布權利、首次啟用與離線能力、以及 macOS 控制能力（CLI/ADB）。僅支援 Windows 之產品**明確分開標示「平台不符（僅支援 Windows）」與「macOS 控制能力：不適用」**；缺乏官方直接頁面依據者一律誠實標示為 **缺證**。

| 候選產品 | 供應者與官方來源 URL | 版本與官方雜湊 | 適用條款與例外 | 平台與使用費用（免費日常遊玩） | 重散布權利（單包離線內含） | 首次啟用與離線能力 | macOS 公開啟停（CLI）與 ADB 能力 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **E1：MuMuPlayer Pro（macOS）** | NetEase；官網：[mumuplayer.com](https://www.mumuplayer.com/)、macOS 支援：[mumuplayer.com/help/mac](https://www.mumuplayer.com/help/mac/)、試用說明：[Mac 試用與會員說明](https://www.mumuplayer.com/help/mac/free-trial-and-membership.html)、條款：[Terms of Use](https://www.mumuplayer.com/terms-of-use.html) | 滾動發佈；官方公開雜湊：**缺證** | [Terms of Use §3.2](https://www.mumuplayer.com/terms-of-use.html) 禁止 `(5) adapt, modify, translate, arrange, distribute, create derivative works, reverse engineer...` 與 `(6) duplicate, copy, rent, lease, sell, sublicense, assign, or transfer`（**明文例外**：限條款明示允許之單一副本下載與授權使用範圍）；**附錄 B（Addendum B）§2.2** 規範 macOS 付費會員要求 | **明確不符**（使用費用：依 [Terms 附錄 B §2.2](https://www.mumuplayer.com/terms-of-use.html) 原文 *「A membership is required in order to use the MuMuPlayer Mobile and MuMuPlayer for macOS」*，並依 [Mac 試用說明](https://www.mumuplayer.com/help/mac/free-trial-and-membership.html) 僅提供 7 天首次免費試用，試用後須付費購買會員方能繼續使用） | **明確不符**（重散布權利：Terms §3.2(5)-(6) 禁止複製、散佈與轉授權；且專案禁止移植付費元件） | **明確不符**（依 [Mac 試用說明](https://www.mumuplayer.com/help/mac/free-trial-and-membership.html) 第 1 步，首次使用須註冊並以信箱驗證碼或 Google 帳號登入啟用試用／會員） | **缺證**（公開條款與支援頁未提供授權第三方離線打包控制之公開 CLI / ADB 規格） |
| **E2：Google Play Games on PC** | Google LLC；官網：[play.google.com/googleplaygames](https://play.google.com/googleplaygames)、安裝說明：[Google Play Help #11358888](https://support.google.com/googleplay/answer/11358888) | 僅 Windows 發行；macOS 版本與雜湊：**不適用** | Google 專有服務條款；官方安裝說明明確指明 *「On your Windows computer, go to play.google.com/googleplaygames」* | **平台不符（僅支援 Windows）**；無 macOS Apple Silicon 版本 | **明確不符**（無 macOS 版本，亦無公開重包再散佈授權） | **不適用**（僅支援 Windows，且 Windows 版為線上安裝並需登入帳號） | **不適用（N/A；僅支援 Windows，無 macOS 控制能力）** |
| **E3：NoxPlayer** | BigNox；官網：[bignox.com](https://www.bignox.com/) | 官方首頁僅載明 `Mac Version : 3.8.5.7 2021/12/16`；官方公開雜湊：**缺證** | 官方首頁未公開開源授權或第三方再散佈許可；完整條款與例外於可核對首頁：**缺證** | **缺證**（官網首頁標示免費下載，但未載明 Apple Silicon M 系列原生支援，Mac 版最後日期停在 `2021/12/16`） | **缺證**（專有軟體，無官方授權第三方重包或離線散佈之依據） | **缺證**（官網未提供 macOS Apple Silicon 離線安裝與首次冷開機官方文件） | **缺證**（官網未提供 macOS Apple Silicon 公開 CLI 啟停與 ADB 控制規格） |
| **E4：LDPlayer** | XUANZHI / LDPlayer；官網：`https://www.ldplayer.net/`（註：自動化檢索回傳 HTTP 403，未完成自動抓頁，須人工以瀏覽器核對） | 官方 macOS 版本與雜湊：**缺證**（官網對自動化存取受限，須人工確認是否僅支援 Windows） | 官方條款頁對自動化請求回傳 HTTP 403，條款全文與例外：**缺證（須人工核對）** | **缺證**（須人工核對官網；若人工確認僅支援 Windows 則屬平台不符） | **缺證**（無可核對官方文件證實允許第三方離線重包散佈） | **缺證**（無官方 macOS 首次啟用與離線文件依據） | **缺證**（若人工核實僅支援 Windows 則 macOS 控制能力亦屬**不適用**） |

---

## 5. 候選方案總覽矩陣

| 候選方案 | 免費日常遊玩（使用費用／平台） | 單包離線內含（重散布權利） | 無首次連網依賴 | 公開啟停與 ADB（macOS ARM64 整套） | 官方 Google Play / GMS 合法來源 | P0 閘門判定 |
| --- | --- | --- | --- | --- | --- | --- |
| **A. Google Android SDK + ARM64 Play Image + ADB** | **明確不符**（SDK §3.1 限應用開發） | **明確不符**（SDK §3.4，保留例外） | **缺證**（乾淨機實測屬 P1） | **已證實**（官方 Emulator CLI + ADB） | **明確不符**（專有 GMS 禁再散佈） | **未通過** |
| **B. 開源虛擬化（B1 QEMU / B2 Cuttlefish / B3 Virtualization.framework）+ AOSP** | **已證實**（不含 GMS） | **已證實**（不含 GMS） | **缺證**（整套 macOS ARM64 組合未實測離線啟停） | **缺證**（各 backend 具公開介面，但整套 macOS ARM64 組合離線啟停與 ADB 未驗證） | **明確不符**（AOSP 不含 GMS） | **未通過** |
| **C1. BlueStacks Air（macOS Apple Silicon）** | **已證實**（官方 FAQ 明載 Mac 完全免費） | **明確不符**（Terms 禁散佈，保留事前同意例外） | **缺證** | **缺證** | **明確不符**（不可合法重包內含） | **未通過** |
| **C2. BlueStacks Desktop（macOS）** | **缺證** | **明確不符**（Terms 禁散佈，保留事前同意例外） | **缺證** | **缺證**（ADB 已證實，CLI 啟停缺證） | **明確不符**（不可合法重包內含） | **未通過** |
| **D. Genymotion Desktop（macOS）** | **缺證**（免費版限個人非商且停用多項功能） | **明確不符**（Terms 禁複製／再散佈，保留例外） | **明確不符**（首次啟用須登入；另有授權金鑰情境之 15 天離線複驗） | **缺證**（免費版不含完整 `gmtool` 指令，啟停能力缺證） | **明確不符**（因 IP 原因預設不含 GMS，改用 Open GApps） | **未通過** |
| **E1. MuMuPlayer Pro（macOS）** | **明確不符**（7 天試用後須付費會員，附錄 B §2.2） | **明確不符**（Terms §3.2 禁散佈） | **明確不符**（首次須登入驗證啟用試用／會員） | **缺證** | **明確不符**（不可重包） | **未通過** |
| **E2. Google Play Games on PC** | **平台不符（僅支援 Windows）** | **明確不符**（無 macOS 版） | **不適用**（僅支援 Windows） | **不適用（僅支援 Windows）** | **不適用（無 macOS 平台）** | **未通過** |
| **E3. NoxPlayer** | **缺證**（官網 Mac 版停在 2021） | **缺證** | **缺證** | **缺證** | **缺證** | **未通過** |
| **E4. LDPlayer** | **缺證**（官網自動存取 403，須人工核對） | **缺證** | **缺證** | **缺證**（若僅支援 Windows 則不適用） | **缺證** | **未通過** |

---

## 6. 停止條件執行紀錄與恢復開發前提

### 6.1 既有原型與禁令遵守確認
- **既有原型保留**：未更動 `src/main.rs`、`src/engine.rs`、`Cargo.toml`、`Cargo.lock` 與 `.gitignore`，既有 Rust 建置與單元測試維持通過。
- **不進入 P1**：因 P0 未通過，本次交付嚴格止步於 P0；乾淨實體機斷網安裝與遊戲實測屬於 P1，現階段不執行。
- **不規避條款**：不抽取 GMS、不內嵌 Open GApps 或非官方商店、不以執行期偷下載替代離線要求、不擅自修改產品需求。

### 6.2 恢復後續階段之必要前提（須由專案負責人決策）
在下列任一前提成立前，專案維持停在 P0 並保留既有原型：
1. **維持原需求並取得合法可交付組合**：取得供應者（含 Google 對 GMS / Play 商店及對應 ARM64 映像與引擎）可核對之明確授權，允許免費日常遊玩且合法單包離線內含，再進入 P1 乾淨機實測；**或**
2. **由負責人正式修訂產品規格**：例如放棄「單包離線內含 Google Play 映像」（改由使用者自行安裝官方受支援環境，且用途符合對應授權），或放棄 Google Play / GMS 依賴改走純開源 AOSP 離線方案。

---

## 7. 可重現查核方式

本目錄另提供唯讀驗證腳本 [`scripts/verify_p0_sources.py`](../scripts/verify_p0_sources.py)，可於相同 commit SHA 重跑：

```sh
# 1. 驗證既有 Rust 原型編譯與回歸測試（不更動任何原型程式碼）
cargo check --locked --offline
cargo test --locked --offline

# 2. 執行腳本單元與隔離負例測試 + 離線精確欄位／必要來源引用／隱私防洩漏檢查
python3 scripts/verify_p0_sources.py --test --offline

# 3. 連線閉環核對所有必要官方來源（XML 清單、Genymotion macOS 卡片 SHA-256、引用條文原文與白名單參考 URL；不含大型封包下載）
python3 scripts/verify_p0_sources.py --live
```
