# Configuration

This page lists every environment variable, `adv-run` option and behavior-selecting Cargo feature, with its default. A change that adds or removes one updates this page in the same commit. Path values and captured output stay local.

Kinds:

- **Feature** changes what the program can do. New features are on by default or not merged; turning one on needs benefit data and no growth in the known-failure list.
- **Comparison** selects an old or new implementation during a migration. Each names the point at which it is removed.
- **Diagnostic** only observes or checks.
- **Fixture** controls self-written tests and the conditions they run under.

## Android display probe

The `debug.adv.probe.rotation` Android system property is diagnostic. Its default
is 0; 90, 180 and 270 select the base layer's SurfaceControl rotation. The
NativeActivity probe reads it on window creation. See
[the Android tools](../tools/android/README.md#surfacecontrol-display-probe) for
the build command and timing output.

## Anonymous report delivery

The launcher builds reqwest with SOCKS support so that report submission and withdrawal work when the configured HTTPS proxy uses `socks5h`. No launcher-specific proxy setting is required.

The report Worker reads the verified destination address from the Cloudflare secret `DIGEST_TO`.
There is no default address. The scheduled trigger runs at 01:00 UTC and skips days without active reports.

## Native Windows launch

The main program runs in its folder by default. Game settings remember a working
directory and launch arguments for each program.

In **Settings → External tools**, Locale Emulator, LunaTranslator and Magpie
each have their own default switch, off initially. A game can follow each
default or turn that tool on or off independently. Paths and preferences stay
on this PC. Removing a shared path clears its automatic launch choices and
leaves the installed tool intact.

- Windows runs both x86 and x64 games. When locale switching is enabled,
  Hitode uses `LEProc.exe` for x86 games and launches x64 games directly.
  You can choose a different executable and profile GUID per program.
  The tool controls the working directory and may supply its own arguments.
  Existing program selections stay active until you disable them or return
  to the global default. Hitode cannot change the locale of a running game.
- Select `LunaTranslator.exe` and `Magpie.exe` to enable their **Start** buttons
  and automatic launches, including for main games detected outside Hitode.
  Installers and alternate files do not start either tool. Hitode skips
  running tools and leaves them open after play.

The Anki controls here use the same deck and connection as **Dictionaries**.

Use **Copy launch command** to make a Windows shortcut or an entry in another launcher. The command uses
`--launch` with the registered game ID and follows the ordinary save preflight.
It always uses the current main program. A path or extra arguments on this
command line cannot override that choice.

**Run another file** uses the selected program's launch options and shares the
main program's save set. To use a different edition, change the main program
and check its save binding first. Hitode groups newly launched processes in a
Windows job when available so a short-lived launcher can hand off to a game
in the same folder. Launching from Hitode minimizes the visible manager.
It restores that window when the last tracked game process exits, unless
you closed it. Games started outside Hitode leave the window as it is.

Use the game's Saves page to review detected save folders and add a location
manually. Windows resolves relocated user folders on this PC. Only approve
specific game folders and game keys under HKCU Software. The launcher keeps
these permissions on this computer. A save profile from another device can
suggest locations, but cannot grant access to them.

In **Background activity and save tracking**, closing the window keeps the tray icon by default.
Click the icon to recreate the library window. Hover to see activity and pending
transfers. Right-click for **Saves & sync**, immediate sync, external detection
or exit. Signing in starts Hitode in the background only if you enable that
option. Turn off the tray option to exit when the window closes.

In **Background activity and save tracking** or the tracked locations on a game's Saves page,
use **Run check** to test ETW. The check briefly writes a disposable file and
a volatile registry value under the current account. It uses the same event
reader as a game. Both events must arrive without reported loss. The check
does not start a game or add a location to the save profile.

No check is required before play. Hitode first tries an active observer,
existing access and the installed service. If Windows denies access, the
first main game you start through Hitode can trigger a Windows consent
prompt for the temporary observer. Hitode does this at most once per run.
Cancel to play with directory observation. You can retry from the tracking
settings. Detecting a game started elsewhere never triggers a prompt.
Only the observer may request elevation. The
launcher and all games keep their usual rights. Consent lasts while Hitode
is running, including time in the tray. Exit from the tray to end it. For
persistent access choose the all-users installer and its default Program
Files location. A standard account may need an administrator to approve the
request. Declining it leaves directory observation and known backups usable.
An attributed write and a file changed by an unknown writer are labeled
separately. With a complete trace, Hitode automatically includes recognized
save slots written by the main game. A paired device can suggest a folder,
but Hitode checks every file against this game's local writes before adopting
that folder. Mixed folders, ambiguous writes and new registry keys can still
need review. Removing an automatically tracked location keeps it ignored
until you clear the rule.

External detection periodically checks for the registered main executable
in its library folder. It can follow one game at a time, including launches
from Explorer or another launcher. An external start skips pre-launch sync
because the game may already be writing its saves. Extremely short sessions
can finish between checks. Exiting Hitode leaves the game open and stops
tracking it. Keep the companion running until the game closes for automatic
backup and sync. Windows notification settings control whether alerts appear.

External sessions and launches where Windows disallows grouping use process
snapshots. They can miss a relay that starts and exits between snapshots.
If discovering new locations fails, Hitode still attempts the ordinary
backup of previously approved locations.

The launcher checks for an interrupted save transaction before starting a game.
After play it makes a local backup of changed tracked progress and queues enabled
transfers. If the program changes, create a separate save set or review the
version and bind the program on the Saves page. A temporary set returns to the
previous set. Temporary progress stays local even if you confirm the return
manually or retry it after an interruption. Selecting that set permanently
allows it to sync again. During recovery, Hitode keeps both required backups
and their sets until the transaction finishes.

To pair over LAN, display the temporary QR code in **Saves & sync**. Scan it on the
other device and paste the link in Add device, or use the short code. Keep it
private until it expires. The QR code is generated locally. Windows protects
the LAN identity and cloud credentials with DPAPI for the signed-in user.

Sharing games is separate from pairing. In **Saves & sync**, expand a paired
device to allow browsing, on-demand play or offline download for a specific
game. The send action grants download access and leaves an invitation on the
PC. The receiver must accept the invitation to download it. Only share a
dedicated game folder. On-demand access permits reading game files. Revoking
access stops future reads but cannot recall copies already received.

Hitode checks the program before granting play or download access, including
when sending an invitation. Other devices can browse unsupported programs.
OpenGL, disc and registry hints indicate possible extra setup.

On the other device, open the PC library under paired devices. Add a title
for on-demand play or download a retained copy for offline use. A paused
download resumes from the existing cache. Release a retained copy before
choosing a new edition. Local edits and saves stay on the receiving device.
Changes to shared assets also count as a new edition. To update a copy after
renaming the main program, restore its original filename on the PC first.
Only a complete, retained copy starts offline. Save sync handles progress
separately, including work matching and conflicts.

Windows can edit shared subtitle settings without running a translation service.
In the game's subtitle settings choose the language and either the game or
global glossary. **Export for Anki** saves UTF-8 text with tab-separated fields.
Use a note type with ID first and map Original and Translation to the fields
shown on the card. Reimport into the same note type to update matching notes.
The file contains current glossary entries. Removing a word does not delete a
card. **Export sync data** saves version 1 JSON for other tools. Each entry
includes an opaque ID, original, translation, kind, language, edit time in Unix
milliseconds and deletion flag. Compare edit times per ID. Only an explicit
deletion flag marks a removal. The ID depends on the work key (or local game
ID), language and original term. Link the work before the first export to
keep IDs consistent across devices. Both exports are manual file transfers.

## Launcher upscaling

Expand **Picture effects** in Settings, Game settings or the pause menu to change upscaling, de-dithering and display style.

The global filter offers Off, Anime4K, CuNNy, ArtCNN and k7_modernAnime; Off is the default.
This user-selected image treatment is an approved exception to the default-on feature rule.
Each game inherits the global choice unless it has an override, including an explicit Off choice.
Global preferences use `adv-launcher.prefs`; overrides use `adv-launcher.upscaling` in webview local storage.
The game overlay changes the override immediately. Super-resolution applies only when the physical viewport enlarges the game canvas.
Video at 720p or above bypasses super-resolution, de-dithering and display styles. This includes canvas-sized video a guest DirectShow renderer presents through Direct3D 9 during `Receive`. Redraws on that device keep the same treatment until the stream ends.
The models are Anime4K Upscale Denoise L, CuNNy2 4x12 NVL, neutral ArtCNN C4F16 and k7_modernAnime FHD x2.
Each runs once at 2x; linear resampling fits the result to the viewport.
With upscaling off, native GPU presentation uses sharp-bilinear sampling: integer enlargement retains hard pixels, while fractional enlargement blends pixel boundaries.

**De-dithering** defaults to Off. Adaptive blends checkerboard shading at the original canvas size before scaling.
**Display style** defaults to Original. Trinitron CRT and Retro CCFL LCD soften their grids at low magnification. Warm paper changes the color balance without a grid.
Both controls work independently of upscaling, including at native size and when shrinking the view. They affect only the game picture. Global choices live in `adv-launcher.prefs` and per-game overrides in `adv-launcher.game-settings`. The pause menu applies overrides immediately.

## Launcher subtitles

Open **Subtitles & translation** in the pause menu to turn on the original text. Subtitles start off. The player remembers this local switch per game. Automatic translation starts off by default. After enabling it, you can turn on **Always auto-translate this game** to authorize future sessions with the saved provider configuration. Sending dialogue automatically may incur charges. Disabling subtitles or automatic translation clears this permission. Changing the provider's format, address, key or model, or switching providers, requires renewed activation. The name, target language and advanced options do not. The bar offers a shortcut when automatic translation was on and needs activation again. If you enable subtitles during startup, automatic detection waits for the first game frame. When the [guest DLL](building.md#text-reader-dll) is bundled, the reader loads it in the foreground Wine process and automatically lists detected text sources alongside GDI draws. Automatic selection looks for kana or Han text without Latin letters. Established hooks also keep short mixed-script lines and punctuation-only reactions. It skips text containing backslashes or Windows drive paths. For other languages, select the source in **Text sources**. It also ignores GDI menu redraws with multiple shortcut labels and removes uniform character doubling from longer hook readings. Automatic selection prefers a manual hook, then detected hooks, then GDI draws. It favors complete lines over partial glyphs arriving within 150 ms. If a hook repeats speaker names before Japanese quotes, the extra copy goes too. Both also apply to sources you select yourself. Only a manual H-Code with the filters off keeps the raw text. The list holds the 128 most recently observed sources. A manual H-Code cannot replace an engine probe at the same address. Builds without the DLL log the missing module and retain manual hooks and GDI.

In **Text sources**, select one or more sources in reading order to bypass automatic selection. For separate speakers and dialogue, select the name first. Tap a checked row to remove it or use the arrow to move it earlier. **Preview next line** temporarily resumes play without translating. New text or the return button reopens the picker with the draft selection. Only sources from the same burst combine. The preview lets you try different orders without sending translation requests. **Filters & H-Code** groups an optional manual code with three independent filters for repeated draws, inline ruby and control characters. The reader remembers accepted codes, selection order and filters per game. The reader waits for all saved sources to match uniquely before showing or translating text. If a source stays unmatched, select it again or choose **Automatic**.

The subtitle bar keeps its configured width as the text changes. Longer lines wrap within the bar, which grows in height for that line, up to the safe height of the window. Settings supplies the default position. Dragging the bar or nudging it in the game overrides that position for this game. Use **Follow global** to remove the override. The in-game Appearance tab and Settings share alignment, lock, width, font scale, background transparency and colors in `adv-launcher.prefs`. Choose left alignment to keep the start of streamed lines fixed. Translation colors follow either the target language or the active translation profile. The preview uses the same colors as the bar. **Translation only** is on by default because the game already shows the original in its own text box. It also applies to a line you translate yourself. Turn it off to see both. It reserves space for the incoming translation while it streams and shows the original on error. Tap **Retry** on the unlocked bar to try again without pausing the game. **Hide subtitles** removes the bar, cancels pending automatic translation and keeps capturing original lines for history. Use **Show subtitles** in the pause menu to resume with the current line. A provider may still charge for requests already sent. You can assign line translation, history and visibility to the quick wheel or custom touch keys. The macOS application menu offers the same actions with ⌘⇧T, ⌘⇧Y and ⌘⇧U. The panel shows these shortcuts next to its buttons and also answers to them.

Long-press the original or translation. If only the selection handles appear, tap the selection to open the system menu. With a mouse, drag across the text and right-click the selection. On macOS, the panel also shows actions beside the selected original. With a controller, use **Select text** in the panel. The displayed line stays in place until you clear the selection, then catches up to the latest reading. To move the bar, drag its padding or start a touch drag without holding. Drag the corner grip or focus it and use the arrow keys to resize the bar and text together. Locking the bar lets input pass through to the game except at its two buttons. Enable **Allow selection when locked** to keep text selection and translation controls active while preventing dragging and resizing.

To look up words offline, import a dictionary under **Settings** → **Subtitles & translation** → **Dictionaries**. Hitode reads `.zip` dictionaries in Yomitan format version 3, such as [Jitendex](https://jitendex.org) or [JMdict](https://github.com/yomidevs/jmdict-yomitan). It includes none itself. Pitch accent and frequency dictionaries add their data to the words of the others. Kanji dictionaries are not supported. Then tap or click a word in the original text, on the bar or in the panel. Hitode finds the longest word that starts there and recognizes inflected forms, so 食べられなかった leads to 食べる. **Next word** continues through the line. With a controller, use **Look up** in the panel. Tap outside the result to close it.

**Tap the original to look up words** is on by default once a dictionary is installed. While on, the original always shows, also with **Translation only**, and a locked bar takes taps. Turn it off to restore both. Results list the dictionaries in the order you first imported them. Importing a newer version with the same title replaces the old one in place. If the title contains a date, delete the old version yourself. The launcher stores dictionaries in `<app_data_dir>/dictionaries/`, about 40 MB for a large one. Android Auto Backup and iCloud backup leave them out.

On Windows, macOS and Android, looked-up words can become [Anki](https://apps.ankiweb.net) cards. On Windows and macOS, install Anki and its [AnkiConnect](https://ankiweb.net/shared/info/2055492159) add-on (code `2055492159`), and keep Anki open. On Android, install [AnkiDroid](https://ankidroid.org) and open it once. Then turn on **Make Anki cards** under **Dictionaries** or, on Windows, **External tools**. Android asks for access to AnkiDroid at this point. If AnkiDroid is not found, check that its API is enabled in its advanced settings.

On Windows, paste a sentence under **Dictionaries** and put the cursor before a word. **Look up** starts at that word, or at the start of the sentence if the cursor is at the end. Enter a translation if desired. You can also select a saved glossary entry in the global or game glossary and choose **Add to Anki**, even without a dictionary. This uses the same note type as Android. Windows cards have no screenshot. The separate **Export for Anki** file uses a custom note type with ID first.

**Add to Anki** then appears next to each word of a lookup. A card shows the word and its line on the front. The back adds the reading, definitions, the translation if there is one, a screenshot and the game's name. A line from the history gets no screenshot. Cards go to the `Hitode` deck. Enter another name under **Deck** to change it, with `::` for a subdeck. Edit the `Hitode` note type in Anki to change how cards look, but keep its fields. The card stays on this device unless you sync Anki. An AnkiConnect API key or a changed port is not supported.

In **Settings** → **Subtitles & translation**, choose the API format and enter the service address and optional key. Enter a model ID or tap **Fetch models** and choose from the list. This queries the configured service without sending a prompt, glossary or game text. The list is temporary. Model access and supported options depend on the provider. Leave **Target language** blank to follow the app language (the default), or type any language name your model understands. Clear the field to follow the app again. New providers start empty. The address and model fields show examples for the selected format. Enter the official base URL below or a compatible gateway’s versioned base.

| Format | Official base URL | Streaming endpoint | Key header |
|---|---|---|---|
| OpenAI Chat Completions | `https://api.openai.com/v1` | `/chat/completions` | `Authorization: Bearer` |
| Gemini GenerateContent | `https://generativelanguage.googleapis.com/v1beta` | `/models/{model}:streamGenerateContent?alt=sse` | `x-goog-api-key` |
| Claude Messages | `https://api.anthropic.com/v1` | `/messages` | `x-api-key` |

A complete streaming endpoint also works. For Gemini, the model in a full URL must match the model field. Use HTTPS or loopback HTTP for a local service. On a trusted LAN, enter a private IPv4 or IPv6 unique local address and explicitly check **Allow LAN HTTP** for that endpoint. Keys and text travel unencrypted. Changing the address or importing a profile requires fresh consent. Public HTTP and HTTP hostnames other than localhost remain blocked. URLs cannot include credentials, fragments or query strings except Gemini's `alt=sse`. Changing the format or base URL clears the previous key. The native launcher stores the active and alternate profiles with their separate keys in `<app_data_dir>/translation/settings.json` with private file permissions. Android backups exclude this file.

Open **Set up translation** or **Translation provider** in the game's subtitle panel to configure the service without leaving the game. Your first provider in a game offers **Save & start translating**, which also turns subtitles on. **Save only** leaves automatic translation off. In Settings, use **Save & use** to activate a provider. **New** starts a separate profile with no key. The selector shows the model if you leave the name blank. The selector remembers the active provider across launches. **Manage** edits or deletes the selected provider. **Test connection** sends one sample sentence using the selected provider and model. This can incur a charge. The test excludes game text, custom instructions, glossary and context. Switch providers from Settings or the subtitle panel. Switching cancels the pending request, clears translation context and pauses automatic translation until you start it again. Deleting a provider removes its key.

Under **Manage**, use the eye to show a saved API key for 15 seconds. Changing focus hides the key. The copy button writes directly to the system clipboard. iOS restricts the item to this device and sets a one-minute expiry. macOS requests local-only, concealed content and Android marks it sensitive. Other apps and clipboard managers may still read a copied key.

Open **Transfer providers** with the **…** button in the provider heading. Choose **Encrypted export** and enter a strong password. Use the eye to check the password before exporting. Copy the encrypted text and send the password separately. On the other device choose **Transfer providers** → **Import** and supply both. An export includes every saved provider and key, up to 1 MiB of encoded text. Import adds new profiles without replacing local ones. On an empty device it selects the exported active provider. Only import configurations from sources you trust and check the endpoint before enabling translation.

Showing, copying and exporting saved keys each require device authentication. Set up a device passcode or account password if authentication is unavailable. Normal translation and profile switching do not ask for authentication.

Open **Subtitles & translation** in a game's library settings to set an H-Code and prepare its glossary before playing. The code is checked on attachment. **Sync subtitles with saves** shares global and game glossaries, H-Code, source hints and cleanup preferences over paired LAN or end-to-end encrypted cloud sync. Both **Settings** → **Saves & sync** → **Sync glossaries and subtitle settings** and the per-game switch start on. Turning off the main switch stops sending and applying these settings on this device, without changing individual game choices. Games you previously excluded stay excluded. Turning off a switch leaves previously received entries in place. No save file is needed for a matched work to share its glossary. For each glossary entry the newer change wins, including a removal. Sync also fills missing preferences without replacing the ones on this device. The combined settings limit is 1 MiB. Keys, original dialogue, history, layout and activation state stay out of these transfers.

Open **Glossary** in the game subtitle panel to enter terms and character names, one original = translation pair per line. Add a role or gender in parentheses after a name to guide the translator. **Save** stores the entries on the device in `adv-launcher.game-settings`, separately for each game and target language. Select original text on the bar or in the panel, including history. Choose **Add term** or **Add name** to edit a draft. On touch screens you can save a new pair and retranslate the line in one action. Returning from the panel or resuming play saves changes. Complete any missing translation after the equals sign or choose **Discard changes** before leaving. **Translate with Hitode** sends the selected text and the line it came from with the glossary and prompt, in a separate request that leaves the live conversation unchanged. If a line is still translating, the selection waits for it to finish. Returning to the current line cancels the wait. Some actions may be on the next page of the system menu. The overlay offers the same actions when the system menu cannot be extended. **Global glossary** in Settings supplies shared entries per target language in `adv-launcher.glossary`. Games inherit them by default. A game entry takes priority, including when the original appears in a different table. You can disable inheritance per game and language.

**Export JSON** writes the two editable tables as a UTF-8 JSON object with `terms` and `names` strings. **Import JSON** adds missing originals to the draft. Review and save before translating.

**Import** next to **Character names** sends the linked work ID to the indicated catalog. For English, a VNDB link or a verified VNDB reference from another catalog allows importing up to 100 original names paired with their romanizations. For Chinese, NextMoe accepts its own IDs and can resolve a VNDB link. Bangumi requests details for up to 16 characters, leads first and then supporting roles. If some requests fail, the names that arrived are kept and the panel says how many are missing. **Include gender on import** adds a note when the catalog provides one. Check the suggested names and save them to use them. Entries with an existing original name are skipped.

**Translate line** on the bar or panel sends the current text, saved glossary and recent dialogue once. The button stays on the unlocked bar, also with **Auto-translate** on, so you can tap it again for another translation. Hold it, or right-click it, to switch **Auto-translate**. It is highlighted while that is on. Enable **Auto-translate** to do this for new readings in the current session. A single matching hook or punctuated GDI reading can translate after settling. A multi-character string delivered in one hit with final punctuation waits 200 ms. A late continuation can supersede an already sent request. Once a hook uses control-prefixed rows it waits longer. An unpunctuated GDI caption alone stays local for review. Matching draws in the same burst count as one candidate after spacing and punctuation normalization. After three settled lines, a new source leaves the established source active and the bar briefly indicates the alternative. Earlier conflicting candidates pause translation while they coexist. Tap the message on the bar (the CC button when locked), review the preselected source or adjust the selection, then tap **Confirm**. This saves the choice for the game and translates only the current reading. Leaving without confirming keeps translation paused while the ambiguity remains. Turning on subtitles alone keeps readings local. A new reading replaces the previous translation. A request the service already has finishes in the background and fills that line in **History**. Up to four can finish this way. **History** shows them as translating until then. Local and LAN services cancel instead, so the current line does not wait. Holding Ctrl for fast-forward pauses automatic requests until release. **Retranslate** bypasses the local cache and replaces the previous turn on success.

Authentication and billing errors pause automatic translation and offer **Edit provider**. Save the correction to resume, or choose **Resume auto-translation** if you fixed the account elsewhere. **Always auto-translate this game** survives the error and a new key or model at the same address. A rate limit defers the latest request with exponential backoff and honors a longer Retry-After up to 24 hours. The current automatic line retries once if still current. The session counter includes dispatched translation requests and compatibility retries. It excludes local cache hits, model discovery and connection tests. Token totals cover only reported usage and can be incomplete when a response is cancelled or a service omits usage.

**History** holds up to 64 previous lines in memory, including repeated lines and quick replies that leave the screen before translation starts. Use the previous and next buttons, left and right arrows or controller shoulder buttons to browse. Copy either language or both, or translate a past line separately. That request carries the translated lines before it, up to the context limit, and leaves the current conversation unchanged. The translation cache holds the last 64 completed results. **Clear context** clears that cache and the conversation while retaining the visible history and vocabulary. Lines translated before that, or with another provider connection, no longer go along with later requests. Closing the game discards history, context and cached results.

In **Advanced**, set **Reasoning effort** to low (default), medium or high. Choose **Provider default** to omit the parameter. If the service explicitly rejects reasoning effort, the launcher retries without it and remembers the successful fallback for that profile. For an unsaved connection test, save the adjusted settings to keep them. OpenAI uses `reasoning_effort`, Claude uses `output_config.effort` and Gemini uses `thinkingLevel`. Gemini 2.5 uses a budget of 128, 1,024 or 4,096 thinking tokens respectively. **Max output tokens** accepts a positive integer. Leave it blank to use the service default or 4,096 for Claude. Some models count reasoning toward this limit. Gemini requests set all four adjustable harm categories to `OFF`. The service may still refuse a passage. Refusals and truncated translations produce distinct messages and are never cached.

Change the **Context limit** (0–16 turns, default 4). A turn is a completed original and translation pair. Zero omits previous dialogue and keeps local reuse enabled. A selection still carries its own line. The launcher sends at most 4 KiB of history. When either limit is exceeded, it retains the newest whole pairs within half the turn limit (rounded up) and 2 KiB, then resumes appending. A stable prefix lets compatible services reuse earlier work. The service may charge for the added input and decides which prefixes qualify for caching.

**System prompt** replaces the built-in instructions. Use `{target}` where the target language should appear. Without that placeholder, the launcher adds a target-language instruction first. Place `{terms}` and `{names}` where you want the glossary and character names. The launcher appends any table without a placeholder and sends the current reading separately. Leave the prompt blank to restore the built-in instructions. **Reset default** resets the effort, token limit, context limit and prompt.

The optional manual input accepts a subset of LunaHook x86 H-Codes. String types are `HS`, `HQ`, `HV` and `HU`. Character types are `HA`, `HB`, `HW`, `HC` and `HI`. Sites use an absolute address in a loaded image or an offset from the image base or a named direct export. Inputs support stack and register offsets, data indirection, padding, code page, full strings, suppressed context and a direct split. The reader accepts either case for the H prefix and type. The full-string flag is uppercase `F`. The launcher saves accepted codes per game. Readings stay in the session.

## Local credentials

Translation profiles and cloud save credentials share device protection. macOS and iOS keep a random key in Keychain and protect each file with XChaCha20-Poly1305. Android uses AES-GCM with a separate Android Keystore key per service. No biometric enrollment, StrongBox or Google services are required. A loaded translation session uses memory for each request.

Windows rejects unprotected credential files. If DPAPI is unavailable, the
launcher reports a storage error and does not write new credentials in plaintext.

On platforms with a legacy plaintext store, Hitode verifies that it can decrypt the new copy before atomically replacing an older plaintext file. If device protection is unavailable, existing plaintext remains readable and new saves can use private plaintext files (mode `0600` on Unix). Settings shows a notice when credentials are stored this way. The next load or save tries device protection again.

An encrypted file that cannot be unlocked is preserved. Unlock the device or keychain and reopen the settings. Copying a protected file alone to a different device cannot restore the credentials. Keep a separate copy of your cloud save passphrase.

## Launcher runtime and library settings

`adv-launcher.prefs` stores interface language (`auto`, Chinese, Japanese or English), playtime tracking (on), background pause (on), Ctrl behavior (hold), FPS display (off), volume (70%) and mute (off).
Choose a style in Settings > Appearance. Desktop and phone use the same appearance preferences. Float is the default style and uses the selected accent for its background (solid, tonal, blended by default, or contrasting). Classic uses neutral surfaces. Upgrading from a version before Float became the default switches the style to Float once. The launcher remembers any subsequent selection. All styles follow the system light or dark mode unless overridden. The accent defaults to blue and can also be sky, teal, green, amber, pink, violet or graphite.

The library opens without a selected game unless a link or return action targets one. Click empty grid space, press Escape or close the detail panel to clear the selection. Filtering out the selected game clears it as well. The compact player does not select a card. With no selection, an arrow key starts navigation at the first visible card.

**Pinch to resize covers** is on by default. Spread or pinch two fingers in the grid or on the Collage shelf to resize covers. The launcher keeps nearby covers loaded as you change direction and applies newly detected cover proportions when the gesture settles.

The Recently played category shows games last played less than seven days ago. The sort of the same name orders the current category without filtering it.

Float opens the desktop library with the most recently played game in a compact player. Sorting and filtering do not change that choice. With no sessions, the player stays hidden. Click the player or a card to open details. Use the chevron, click empty grid space or press Escape to collapse details into the player. Click empty space again or press Escape to dismiss the player for this visit. The grid and toolbar move together unless reduced motion is enabled. A narrow window uses a sheet. On phones, the first row holds search, sorting, statistics, import and settings. Tapping search expands the field across the toolbar. The four category filters stay available below in the same frosted style as the desktop sidebar. The highlight slides between filters horizontally on phones and vertically in the sidebar unless reduced motion is enabled. When space is tight, the categories switch to icons only. The game detail keeps the launch button, favorite, settings and more actions in one row at every width. Covers fade under the navigation as the library scrolls. The compact player at the bottom identifies the last available game by cover and title. Tap the summary for details or the play button to resume. Scrolling the library dismisses the compact player at every window size.

Immersive shows a featured game and a strip of covers. On large windows the cover takes the height of the screen and lights the ground around it. Wide art fills the top right corner and melts into that light instead of ending at an edge. The introduction of the game stands above the actions when one is known. Swipe horizontally or use Left and Right to switch games. Open All games to search, filter or arrange the library. Escape returns to the featured game. The background takes its colors from the visible cover and its light or dark ground from the current mode, with Solid, Glow, Sunbeams (default) and Type variants saved separately from Float's background. The Play button takes the color of the cover that differs most from the background, if there is one. With Sunbeams the color deepens along the beams towards the cover; Glow and Type instead guide framed cards with soft light sampled from the cover.

In either style, use Ctrl/Command+F or / to focus search. Enter selects the first result. Down moves keyboard focus into the results. Returning from save management restores the selected game.

Collage uses the accent to choose an illustrated day or night scene. The palette previews all eight scenes in the current light or dark mode. Stickers and the player thumbnail follow each cover's aspect ratio. On phones the player shows the name of the selected game. Click the same sticker again, click empty space or press Escape to clear selection. Scrolling hides the player until scrolling stops. Clearing the selection keeps it hidden. Drag a sticker with the mouse or hold and drag on touch to change the order, including when stickers are tilted. Align stickers straightens each row without changing the order. Holding a sticker near the bottom scrolls only to the last row and its player clearance. The illustration covers that entire area during a drag.

The palette reveals the new illustration from the selected swatch. During a window resize the illustration stays visible and the stickers scale together, then move into their new rows when the drag stops. Reduced motion skips the transitions, including the Immersive drawer, moving backgrounds and Collage player.

Collage remembers its size separately from the grid. Use the cover size slider in Arrange or on the wide toolbar (65–155%). With pinch zoom enabled, use two fingers or Ctrl/Command plus the mouse wheel. The slider and pinch gestures preview the size continuously and save it when the gesture ends. Ctrl/Command with plus or minus also changes the size and Ctrl/Command with zero resets it.

Float uses a two-column layout for settings and play statistics on wide windows. The statistics summary highlights the most-played game in the chosen period. The game menu keeps shortcuts together, beside the settings on short desktop windows and near the top of the phone drawer. The in-game controller and radial editors share their controls with the Settings pages. In the browser development server, starting an available game opens a simulated scene for testing the pause menu. No executable runs. Open `?game` to enter the first sample directly. Combine it with `?phone&game` for touch controls. Append `&cutout` for a notch or `&cutout=hole` for a camera hole. The cutout follows the top edge in portrait and the right edge in landscape. Single-game imports preview the selected VNDB thumbnail at its original aspect ratio. In the browser preview, VNDB candidates come from the in-memory sample library without a network search.

The style registry in `skins.ts` pairs each skin with a shared layout and grid gap. Use `data-layout` for common layout rules and `data-skin` for palette or shape overrides. The light or dark mode and accent remain independent. Visible covers supply local hues for details and shadows when the webview allows pixel access. Hidden, missing or unreadable artwork uses the accent hue.

Library covers with a width-to-height ratio of at least 1.3 span two columns when possible. Cards crop from the center and the detail view shows the full image.

Card text (title and brand where available) is centered by default. All styles and layouts share the same choice of left-aligned, centered or hidden text. Players who previously hid titles keep that choice. Hiding text preserves accessible names, search and detail titles. Unavailable games are dimmed by default. Turning off dimming leaves status badges, recovery actions and launch restrictions in place.
Settings > Advanced settings stores global overrides in `adv-launcher.prefs`: `system` holds the Windows environment and MIDI SoundFont, `tuning` the rest. A game's settings open the same page for that game; its `tuning` and `system` in `adv-launcher.game-settings` keep only what differs from the global choices. Changes apply at the next game launch.
The Windows environment covers region and interface language, time zone, Windows version, the date and environment variables. By default the region follows the game's encoding, the time zone follows the region, and games see Windows 10 and today's date. A date offset counts whole days, from 16800 back, which stays after 1980, to 36500 ahead; the page shows the date in the game's own time zone. Variables reach only the game's programs and do not configure Hitode or Wine. A game's variables join the global ones and win when names match; a value may name another variable as `%NAME%`. An imported SF2 or SF3 SoundFont replaces the bundled MIDI bank, which still plays when the file cannot be loaded.
Reset restores JIT with fast compilation, tiering, region linking, asynchronous compilation and the code cache. Row batching and automatic worker selection are on by default. Workers range from 0 (inline) to 64. Time skipping and audio are on, Shader Model 3 is off, and codecs use native acceleration.
Turning off tiering (`--no-tiering`) keeps the AArch64 JIT at Tier 1 for the game and its child processes. Optimized loops and worker jobs stay off.

Settings > Feedback and privacy > Report history shows anonymous submissions and the latest local crash report for each game. Settings > Debugging & diagnostics links to the same history. Highlight GPU redraw regions marks the areas updated each frame. On macOS and Android, enabling the local debugger allows inspection and control from the next game launch until the launcher exits. Android accepts adb shell or root peers. Both debug switches apply at the next game launch and reset on launcher exit.

Per-game settings in `adv-launcher.game-settings` override proportional scaling with integer, stretch or mobile custom aspect/zoom modes (`customAspect`, `customZoom`) and Ctrl hold with toggle mode. On mobile, selecting custom scaling also offers an interactive full-screen frame ratio editor from the pause drawer.
Launch arguments are stored there for each executable. The launcher passes the text as typed when it starts that executable as the game's main program. An empty field keeps the default command line.
The launcher offers Japanese (932), Simplified Chinese (936) and Traditional Chinese (950 / Big5) for game text when importing games and in per-game settings.
Font replacements, smoothing and up to four ISO images on D: through G: apply on the next launch; font and disc defaults follow the game and mount nothing.
The per-game Chinese font menu overrides common simplified and traditional Chinese families, including SimSun, SimHei, Microsoft YaHei and MingLiU.
The three font menus offer imported, shipped and host families; Auto restores the runtime's default matching.
A choice leaves out the families its target's file holds itself, wherever that file is installed, so a collection such as MS Gothic keeps each face; choices never chain.
A game's settings also list the families its last run asked for that no installed face or catalog replacement provided, each with its own replacement menu; those choices win over the three menus. Windows bitmap families such as System never appear there, and the list stays on the device, out of reports.
Importing a font file only installs it for the game; desktop launchers keep a copy among the imported files, as mobile ones do. An imported file that went missing offers no families until it is found again.
Imported font files are installed for the game's processes; a missing file is skipped with a diagnostic warning.
Every session also installs the font files in the game's directory and its subdirectories named with "font", and those installed in the prefix.
Font files dropped into drive C:'s `windows\Fonts` folder need no registry entry and serve every game; the Wine environment page counts and opens that folder, and the font menus offer its families with the host's.
A game's settings list its imported and shipped files.
Volume, mute, scaling and FPS controls in the game overlay apply immediately.
Snapshots include the independent game data directory and registry. Automatic backups default to on with five retained copies; retention choices are three, five or ten and exclude manual backups.

Under **Saves & sync**, keep your existing WebDAV or S3 repository as the
primary and add up to seven more destinations. Cloudflare R2 uses the S3
settings. The primary controls sync on launch and exit. Each destination
has its own credentials, passphrase and pinned repository ID. The original
configuration stays in place. Extra settings live in
`saves-sync/repositories/`. Remove additional destinations before changing
or clearing the primary. Removing a destination leaves remote objects intact.

Paired LAN sync works by itself and alongside repositories. A device with the
game can carry progress between its configured repositories and paired peers.
A sync considers already received LAN saves and reachable repositories together.
If a repository is offline, the others continue and the game stays pending for
retry. A pull also queues other paired peers, including those offline at the
time. If a later repository supplies a new save during publication, the group
stays pending so earlier destinations receive it too. Concurrent saves need a choice when neither descends from the other.
A disconnected device can introduce another choice when it reconnects.

A save repository can also use an existing dedicated directory or SMB share.
Choose an empty folder for a new repository. Keep it separate from game files
and live saves. The operating system must allow the app to reopen that path.
For SMB use the signed-in Windows account on port 445, or enter the server,
share and credentials on the other platforms. All writers need file locking
and atomic replacement on the same filesystem. A folder in a replication
tool that gives each device its own local copy does not provide these guarantees.

A Windows companion can host an encrypted save repository while the manager
is closed. Grant access separately to each paired device. Members share the
repository passphrase and can read and write the whole repository. Ordinary
pairing and game sharing grant no repository access. Revocation stops future
requests but cannot remove data already copied. The host needs neither a local
copy of the game nor elevated privileges. Device A and device B can connect at
different times as long as the host is reachable at each handoff.

On a NAS, use a dedicated folder over SMB, an existing WebDAV or S3 service,
or [deploy the S3 gateway](building.md#nas-save-repository). The gateway
serves one private bucket. Choose an S3-compatible repository in Hitode,
use HTTPS on port `7443`, region `us-east-1`, path-style addressing,
bucket `hitode-saves` and access key ID `hitode-player`. The secret access
key is the content of the player secret file. Use a separate repository
passphrase for end-to-end encryption. Keep a recovery copy of it off the NAS.
All devices using the same bucket and prefix need the same passphrase.

Cross-device save sync stores device identity, paired LAN peers, cloud settings and credentials under `<app_data_dir>/saves-sync/` (excluded from Android Auto Backup). LAN sync defaults to on (`lan.json`). While active it listens and advertises this device even before pairing, including while the Windows companion runs in the tray. Turning off LAN sync stops both. Pairing permits save sync. Sharing a game needs a separate grant. A tray sync request during play waits until the game exits. Devices find each other's saves by the linked work: its VNDB, Bangumi or NextMoe ID, or the executable's fingerprint when no work is linked. A game takes the ID another device already uses, and devices in sync by fingerprint stay so after one of them links a work. The save page shows the key and accepts a manual one. Cloud credentials use [local credential protection](#local-credentials). Cloud sync supports WebDAV and S3-compatible stores (`cloud.json`, `cloud-secrets.json`) with HTTPS required by default, automatic launch and exit sync on by default, and end-to-end encryption on by default (Argon2id key wrapping, opaque blob paths and XChaCha20-Poly1305 with path-scoped AAD).

Automatic update checks default to on (`autoCheckUpdates`). The launcher checks the latest GitHub release in the foreground library at most once every 24 hours. Settings shows the installed version and offers manual checks even when automatic checks are off. A newer release is offered as a download link, and on macOS from a writable `.app` bundle it can also download, verify its hybrid Ed25519 + ML-DSA-87 signature, replace the bundle and relaunch in place.

On iOS, JIT warnings are shown by default; "Don't remind me again" on the library banner persistently hides both the banner and game-launch warnings (`hideJitWarnings`).
Settings > Storage on iOS has a switch that copies game folders into the app on import (`copyImports`, off by default because a copy takes space); it serves signatures that the system gives no access to picked folders. Copies appear under Manage game storage. The import offers the switch when the signature names another bundle identifier, when access is denied and once when the picker returns nothing; `folderAccessHintSeen` records that a folder was read in place or that the last offer was shown.
LiveContainer folder-import guidance is shown once and records `liveContainerImportHintSeen` when displayed.
On mobile, `hideControls` hides persistent in-game touch controls and the pull handle while playing (default off, leaving the pause menu reachable via system back on Android or left/right screen-edge swipes on iOS); its first display records `hideControlsHintSeen`.
Reusable mobile custom key layouts (opacity, auto-dim, per-key scale, hold/toggle mode and 4-way/8-way D-pads) and per-game layout selections use `adv-launcher.key-layouts` (default off, using the standard touch controls); an active custom layout hides the default sidebars and pull handle.
Both JIT and mobile guidance choices use `adv-launcher.prefs` and survive launcher restarts.

The import page lists VNDB candidates for the game and links only the one the user picks; the default is no link. Searching accepts names, `v` identifiers and VNDB visual novel links, ten candidates per page. Buttons below the list search NextMoe or Bangumi instead.

A work is identified by its VNDB ID. NextMoe and Bangumi add introductions and names, mostly in Chinese, and stand in for games VNDB does not list: such a game keeps the ID of the entry the user picked. When that entry, or one that shares an ID with it, later names a VNDB entry, refreshing the metadata adds it and keeps the title and cover. Linking an entry of either source also links the VNDB entry it names. Metadata in the game menu shows the sources of a game and adds, removes or replaces them. Entries are added by the IDs the sources share. Without one, Bangumi is searched by title, and only an exact title with the same year or developer is accepted. The introduction shown follows the launcher language: Chinese and Japanese prefer NextMoe, then Bangumi, then VNDB, and English prefers VNDB. A text in a language of the reader always comes before another language, and one written by people before a machine translation. Settings → Fetch metadata automatically lists the sources by priority: raising one prefers its introductions among those in the same language, and asks it earlier when VNDB finds nothing. VNDB is always searched first at import and stays the key of a work. Its cover is the default; when VNDB has none, the cover of another allowed source is used. Changing a cover offers those of every linked source beside the VNDB releases.

A one-time guide in the library, or on the first import, offers all sources preselected and sends nothing until the user agrees; dismissing it changes no source. Agreeing to NextMoe also fetches introductions for the games already linked to VNDB. Settings has a switch for each source. With NextMoe or Bangumi on, linking a work sends its ID or title there, and an import sends the game name when VNDB finds nothing. Settings → Cover lookup can fetch NextMoe introductions for all games linked to VNDB and sends only their VNDB IDs. Bangumi hides some entries from anonymous users. A connected account authorizes Bangumi search, subject and character lookups. Media downloads do not include credentials. NextMoe limits anonymous requests per address and day.
With VNDB on, an import searches it by game name. The choices live in `adv-launcher.prefs`. Metadata lookups never send files, paths or play history.
Search and import previews use VNDB thumbnails. Settings → Cover lookup sets the cover quality for imports, links, cover selections and refreshes. High (default) keeps the original. Medium downloads the original and saves a JPEG at quality 85, fitting the longer edge within 1280 pixels without upscaling. Low requests the thumbnail directly. Original downloads are limited to 2 MiB and 16 megapixels. If downloading, processing or caching the original fails, the launcher tries the thumbnail.
The launcher stores the image in `covers/` and its filename with the metadata in `library.json`. Refreshing preserves the independently editable display name. Existing covers stay in place until refreshed.
Unlinking leaves the display name and game data intact and disables automatic reassociation for that entry.

After selecting a VNDB work during import, use Choose cover. For an existing game use Change cover in its menu, even without a VNDB link. For a game linked only to another source it offers that source's cover and local images. The picker switches between Cover and Immersive art slots and aggregates release covers, NextMoe banners/covers/CGs, VNDB screenshots/CGs, in-game PNG screenshots from `screenshots/<game_id>/`, and local uploads. Drag inside the frame to move it, drag an edge or corner to resize it, or use the zoom slider or a two-finger pinch. Free mode allows independent changes to width and height. Import keeps a thumbnail draft until confirmation. Changing the selected work drops the draft. Saving requests only the selected cover and applies the same relative crop to the downloaded image. Local JPEG, PNG and WebP files up to 24 MiB are processed on the device. The saved image is limited to 2 MiB.

When NextMoe is enabled, linking, enriching, refreshing or filling entries also caches a high-resolution widescreen cover `banner` in `covers/` as the default Immersive art — only when the game's default cover is not already horizontal (`> 1.2:1`), the banner originates from real cover art (never an in-game screenshot fallback), and its dimensions are at least `800×450`. When the work references a Steam AppID and lacks a sharp `1280×720+` non-ultranarrow cover banner from NextMoe, Hitode upgrades to Steam's official CDN `page_bg_raw.jpg` (`1438×810` textless 16:9 key art) and also surfaces Steam's official CDN Hero (`library_hero_2x.jpg` / `library_hero.jpg`) and portrait covers in Change cover. Low-resolution scraped artworks (screenshots below `800×450`, covers below `600×400`) are filtered out automatically, and VNDB/NextMoe screenshots are only offered for manual selection in Change cover, never chosen automatically. Immersive mode and its launch backdrop prefer the game's custom Immersive art, then its cached banner, then its main cover; grids, Collage stickers and the Immersive strip keep the main cover. Original covers, banners, custom covers, custom Immersive art and their derived upscaled JPEGs under `covers/upscaled/<filter>/` all live under `covers/` and share unified storage accounting, archival and orphan cleanup.

Settings → Cover lookup refreshes the filtered games by linked catalog ID and shows their catalog titles alongside any different display names. Batch updates skip custom covers unless Replace custom covers is selected. Search unlinked games sends those titles only on request and leaves each match for review. Choose a cover for a candidate before applying its metadata. Closing the picker returns to the selected candidate without discarding the search. Stop finishes the current request. Leaving the page stops the queue. Failed updates keep the previous art.

Settings → Cover lookup also offers Cover upscaling (`coverFilter` in `adv-launcher.prefs`, defaulting to follow the global upscaling filter, or selecting Off, `IllustrationJaNai V3` Denoise (`fdat-denoise`) / Detail (`fdat-detail`), Anime4K, CuNNy, ArtCNN or k7_modernAnime independently) and Auto upscale threshold (`coverUpscaleThreshold`, defaulting to strict `1080p`: short edge below 1080 and long edge below 1920, with `720p`, `1440p` and All options up to 2560 pixels on the longer edge). The `IllustrationJaNai V3` options run `FDAT_M` natively on `adv-gpu` (Metal and Vulkan) with zero external runtimes, downloading only the 14.4 MiB compressed `.safetensors` entry for each model and scale on first use via HTTP Range with SHA-256 verification into `models/` (counted under Cache in Settings → Storage and removable via Clear cache). Each game can override cover upscaling in Change cover (`adv-launcher.cover-upscaling`: automatic, force upscale or keep original; forcing upscale when both global and cover filters are off uses CuNNy). Large cover views upscale qualifying local covers on demand on a background GPU worker that pauses while a game runs and releases its device when idle; original covers in `covers/` stay unchanged and derived JPEGs are cached under `covers/upscaled/<filter>/` and pruned alongside unused covers.

JaNai defaults to 2× on Android and A-series iPads and iPhones. On a desktop GPU or M-series iPad with FP16 matrix support, it can use native 4× when the input long edge is at most 1024 px and doubling would still fall short of the selected resolution. M1 and M2 iPads first need a sufficiently fast 2× run on a cover with at least 25,000 latent pixels. M3 and later can start at 4×. iPad uses compact tiles and defers new 4× work in Low Power Mode, under serious or critical thermal pressure, or with less than 512 MiB of app memory available. A failed GPU run at 4× retries at 2×. A 4× run taking at least 10 seconds, or an eligible sample exceeding 20 µs per latent pixel, limits subsequent work to 2× for this session.

The cover threshold is disabled when effective cover upscaling is off. The launcher keeps the selection for the next time upscaling is enabled.

On Android, JaNai keeps a local Vulkan pipeline cache alongside the models. Clearing the model cache also removes these compiled pipelines. The FP32 JaNai path can use larger tiles for inputs of at least 518,400 pixels when the GPU supports the buffer size and at least 2 GiB of system memory is available. A 1280×720 input then uses four tiles, with reflected edges and an eight-pixel overlap for blending. Large tiles require about 353 MiB of GPU scratch space. The worker drops the previous buffers before switching sizes and falls back to compact tiles if allocation fails. Different tile boundaries can cause minor pixel differences because the model uses attention within each tile.

Settings → Storage → Manage covers opens the same list. Cover files count separately from data and runtime files. The page lists original images, unlinked files and upscaled images separately. Smart cleanup removes unlinked files, temporary files and upscales that no game or archived record needs under its current filter, threshold and overrides. Expand Manage upscaled images to clear one model’s images or all upscales. Model downloads count toward the separate launcher cache. Change cover can clear the game’s private upscales across both slots or rebuild the selected slot from the saved image without fetching artwork. Shared upscales survive single-game cleanup. If the editor cannot read cache usage, Recalculate size retries the measurement without removing any files. Large views generate missing upscales on demand. Custom covers are stored separately from the metadata link, survive unlinking and stay with archived play records. Reset cover restores the cached default or retrieves it from the linked catalog when needed. Browser preview changes last for the session.

### Play accounts, records and reviews

Open **Settings → Metadata sources & accounts**. The lookup switches and account connections are independent. Sign in to NextMoe in the system browser using Hitode’s public OAuth client and a one-time loopback callback with PKCE. For Bangumi, enter a personal token with collection write access. VNDB requires both listread and listwrite. Each device connects directly. Disconnect removes the local credential. Revoke access on the service itself to invalidate the token.

The host stores personal tokens and the NextMoe refresh token under `<app_data_dir>/play-accounts/` using device protection. Windows uses DPAPI for the signed-in user. Without device protection, connections last for the session. Neither LAN nor cloud saves contain these credentials.

Open **Play history & reviews** below the play button in game details or from the game menu. In Immersive, use the pencil button next to Saved data. Compact windows show the actions in one row above the cover strip. The draft is saved locally. Select a source and read its linked entry before importing or submitting. Import copies the available fields and leaves local play statistics intact. Submitting a rating keeps the online review unless you explicitly replace it. A changed online record requires a refresh. NextMoe and Bangumi use whole points and VNDB accepts tenths. NextMoe ratings are public and require a recommendation. Create a Bangumi collection by syncing a status first. Its privacy setting defaults to private here. VNDB votes, dates and potentially visible list notes are separate actions. Hitode cannot publish a VNDB review through the list API.

NextMoe can receive this device’s cumulative minutes on exit if enabled for that game, work and account. This requires playtime tracking. A failed upload is retried on startup or when connectivity returns. Totals never overwrite a larger value. The service limit is 60,000 minutes.

**Settings → Saved data → Sync and combine playtime** is on by default. It follows save sync for matching work keys. Change the per-game setting under Saved data → Cross-device sync or Play history & reviews. A game without a work key remembers the choice until you link it or set its cross-device work key. Cross-device sync on the review page jumps to that section in Saved data. The device switch keeps individual exclusions, and turning off playtime tracking pauses sharing. If saving a tracking change fails, the previous setting stays in effect. If sync settings cannot be read, Hitode preserves the file and suspends publication. Choose Retry once the file is accessible again. Paired LAN and end-to-end encrypted cloud sync exchange cumulative seconds and daily counters. Library statistics combine each device once, even over both transports. Turning it off hides remote totals. It does not erase copies already received elsewhere. Review drafts, raw sessions, credentials and external posting permissions stay local.

## Environment variables

Header macros, placeholder names in script examples and names read only to clear old environments are not listed. Defaults come from the code that reads each variable.

| Name | Kind | Default |
|---|---|---|
| `ADV_A64_BASELINE` | Diagnostic | Off. Set to `1` to hold site plans at Tier-1 baseline and disable resident and worker overlays. |
| `ADV_ANDROID_SHELL_BUILD` | Fixture | Build-time label `unrecorded` |
| `ADV_ARTIFACT_ROOT` | Fixture | The repository `target` |
| `ADV_AUDIO_CAPTURE_CALLBACK` | Diagnostic | No output |
| `ADV_AUDIO_DUMP_CHUNKS` | Diagnostic | Off; on when set |
| `ADV_AUDIO_DUMP_DIR` | Diagnostic | No output; needs `ADV_AUDIO_TRACE` |
| `ADV_AUDIO_MUTE_DEVICE` | Diagnostic | Off; `1` mutes the physical output |
| `ADV_AUDIO_TRACE` | Diagnostic | No output |
| `ADV_CODESIGN_IDENTITY` | Feature | Unset: `tools/macos/package.py` signs ad hoc |
| `ADV_CONTROLLED_FAULT_CASE` | Fixture | Unset; set by the parent test |
| `ADV_CPU_DIRECT_PROBE` | Fixture | Unset; set by the parent test |
| `ADV_DDRAW_LEGACY` | Diagnostic | Off. Set to `1` to force the DirectDraw-only path by refusing native Direct3D interfaces. Use for the DirectDraw 3D exposure comparison. |
| `ADV_DEBUG` | Diagnostic | Off; `1` serves the interactive debugger, as `adv-run --debug`; `damage on` / `damage off` toggles the GPU damage overlay |
| `ADV_DLL_DRIVER_RUNNER` | Fixture | Unset: skip the runner check |
| `ADV_ENGINE_BENCH_ENGINES` | Fixture | Both the interpreter and the platform engine |
| `ADV_ENGINE_BENCH_SCALE` | Fixture | `100` percent of the default iterations (1 to 1000) |
| `ADV_ENGINE_BENCH_WORKLOADS` | Fixture | All workloads |
| `ADV_FIXTURE_ENV_83F2` | Fixture | Set and cleared by the fixture |
| `ADV_FIXTURE_OTHER_83F2` | Fixture | Deliberately undefined variable read by the fixture |
| `ADV_FONT_DIR` | Feature | System font folders only |
| `ADV_FONT_PROFILE` | Fixture | No controlled font profile |
| `ADV_FORCE_D3D9` | Diagnostic | Off. Set to `1` to refuse D3D10 and D3D11 device creation so titles with a D3D9 fallback use it. |
| `ADV_VERIFY_SOFTWARE_FRAMES` | Diagnostic | Off; any value compares incremental software storage and conversion against full-frame references |
| `ADV_HOST_FEATURES` | Diagnostic | Every detected feature; can only turn features off |
| `ADV_HOST_FEATURES_REPORT` | Diagnostic | Off |
| `ADV_INTERP_TRACE_DIR` | Diagnostic | No output |
| `ADV_INTERP_TRACE_MAX` | Diagnostic | `4096`, at most 100000 |
| `ADV_INTERP_TRACE_OPERANDS` | Diagnostic | Off |
| `ADV_INTERP_TRACE_RANGES` | Diagnostic | No ranges; set with `ADV_INTERP_TRACE_DIR` |
| `ADV_INTERP_TRACE_START` | Diagnostic | No delay; when set, observation starts at that PC |
| `ADV_INTERP_TRACE_WATCH_DWORD` | Diagnostic | None; watches one DWORD at interpreter dispatch boundaries |
| `ADV_INTERP_TRACE_STACK_WORDS` | Diagnostic | `4` (0 to 8) |
| `ADV_IOS_JIT_AT_LAUNCH` | Fixture | Unset; `enable`, `ddiStatus` or `downloadDdi` runs that JIT helper task at launch |
| `ADV_JIT_MAP_DIR` | Diagnostic | No output |
| `ADV_JIT_VERIFY` | Diagnostic | Off; `1` or `strict` |
| `ADV_MMIO_TRACE` | Diagnostic | No output |
| `ADV_PERF_MAP_DIR` | Diagnostic | No output |
| `ADV_PERSONALITY_STRICT` | Comparison | Off: only implemented and reviewed exports are discoverable. Removed when the dynamic export policy comparison ends |
| `ADV_PRINTF_DIAG_PATH` | Diagnostic | No output |
| `ADV_PRINTF_DIAG_WORDS` | Diagnostic | Empty filter; needs `ADV_PRINTF_DIAG_PATH` |
| `ADV_PRIVACY_TERMS` | Diagnostic | The local `.privacy-terms`, if present |
| `ADV_SAMPLES` | Fixture | Unset: tests that need games skip; `tools/smoke.py` reads its game list from `smoke.json` there |
| `ADV_SMOKE` | Fixture | The game list of `tools/smoke.py` (shape: `tools/smoke.example.json`); unset: `$ADV_SAMPLES/smoke.json` |
| `ADV_SHELL_LOG_TEST_CHILD` | Fixture | Unset; set by the parent test |
| `ADV_SOUND_BANK_CHILD` | Fixture | Unset; set by the parent test |
| `ADV_STATIC_CODEC_TEST_IMAGE` | Fixture | Unset: skip the local PE fixtures. Takes a path list with a Theora and SSE MDCT image first, and an optional x87 MDCT image second. |
| `ADV_TEST_FFMPEG` | Fixture | `ffmpeg` |
| `ADV_TEST_GPU_BACKEND` | Fixture | Automatic; `vulkan` or `metal` |
| `ADV_TEST_DISC` | Fixture | None; a read-only disc image must be given |
| `ADV_TEXT_DIAGNOSTICS` | Diagnostic | Off |
| `ADV_TIER1_CENSUS` | Diagnostic | Off; census of x87 exact-path forms |
| `ADV_VERIFY_FRAMES` | Diagnostic | Off; `1` executes full D3D9 and D3D11 frames and asynchronously compares pixels outside computed damage with the previous readback |
| `ADV_WINE_DIST` | Build / Fixture | The Wine installation bundled with the player; required for playable builds; `tools/macos/package_launcher.py` downloads the pinned build when unset. Unset: Wine integration tests skip and pass; set: it must be complete |
| `ADV_WINE_PROBES` | Fixture | Set by device runners to probes the host built; elsewhere tests build them |
| `HITODE_ANDROID_ASSET_DIR` | Build | Set by Gradle to the variant's generated assets directory. Unset outside Android packaging |
| `HITODE_ANDROID_ID_SUFFIX` | Build | Base ID `org.hitode.launcher`. Set by `package_launcher.py --side-by-side`. Debug builds append `.dev` |
| `HITODE_NAS_BIND` | Build | `127.0.0.1`. Address on the NAS for the TLS listener |
| `HITODE_NAS_CERT` | Build | Required absolute path to the PEM certificate chain |
| `HITODE_NAS_KEY` | Build | Required absolute path to the PEM private key |
| `HITODE_NAS_SECRET` | Build | Required absolute path to the player secret file (64 hexadecimal digits) |
| `VK_DRIVER_FILES` | Fixture | Unset: Vulkan loader discovers drivers. The lavapipe CI job selects its software ICD explicitly |

The `adv-dx/d3d9-counters` Cargo feature adds a D3D9 work report: retained
recording bytes and lookup operations per draw, changed entries per StateBlock
Apply, and eliminated dead frames/passes. It is diagnostic only. Builds without
the feature compile out the instrumentation. Lookup counts cover resource
identity resolutions and current/base content-version table probes in recording;
they exclude backend work and damage-history bookkeeping.

Build `adv-run` with `--features adv-shell/gpu,adv-shell/graphics-counters`
for the `graphics_parity` JSON report. Compare the same interval of a
title with and without `ADV_FORCE_D3D9=1`. The report counts guest GPU queue
submissions, bytes written into GPU-visible upload storage, and readback
payload bytes. Each front reports presents, published damage area in pixels,
and successful map or lock operations. `constant_time_maps` counts the
fixed-work paths that neither wait on GPU work nor copy or walk the resource.

`adv-device/test-support` is a fixture feature enabled by dev-dependencies. For
graphics it provides frame capture, submission pauses and simulated device loss;
for audio it provides `adv_device::sim`, a simulated output driven by a manual
host clock. Builds without it omit these hooks.

## adv-run options

`Options::parse_args` in `adv-shell` is authoritative; `adv-run --help` prints the same options. The library interface and the Android app configure themselves separately. Options that pick values of one capability share a row.

| Option | Kind | Default |
|---|---|---|
| `--exe` | Feature | Required; also accepted as a positional argument |
| `--wine` | Feature | Required: the Wine userland installation the game runs on |
| `--wine-prefix` | Host path override | One prefix shared by every game, beside the data folder |
| `--backend` | Diagnostic | `jit` (Tier 0 with the a64 translator); `interpreter` optional |
| `--no-time-skip` | Diagnostic | Absent: startup clock polling and Ctrl time skip allowed when their conditions hold |
| `--codepage` | Feature | `auto`: 936 for marked or mostly GB2312 executables, otherwise 932; `932`, `936` and `950` (Big5) override |
| `--headless` | Fixture | Off: a host window is shown |
| `--codec-kernels` | Diagnostic | `native`; `guest` runs guest code and `verify` compares guest and native results. The report's `codec` section includes MDCT and Theora counters. |
| `--audio` | Feature | Off; headless runs simulate the device. To become default or be removed with the normal-play audio baseline |
| `--hidden` | Fixture | Off |
| `--gpu-software` | Diagnostic | Off: the adapter is chosen automatically |
| `--headless-gpu` | Fixture | Off; needs `--headless`, and a `gpu` build except on macOS |
| `--d3d9-sm3` | Feature | Off. To become default or be removed at capability acceptance |
| `--d3d9-shader-cache` | Host path override | Defaults to `--data-dir/artifacts/gpu`; stores bounded WGSL, portable pipeline recipes and supported native driver caches |
| `--width` | Feature | `640` |
| `--height` | Feature | `480` |
| `--frames` | Fixture | No frame limit |
| `--seconds` | Fixture | No wall-clock limit |
| `--data-dir` | Feature | `target/adv-data/<exe>` |
| `--cdrom` | Feature | None; repeat to mount read-only disc images |
| `--install-dir` | Feature | None: `C:\Program Files` lives in the data folder |
| `--program` | Feature | None: the EXE runs |
| `--arguments` | Feature | Empty; needs `--program` |
| `--report` | Diagnostic | No output |
| `--screenshot` | Diagnostic | No output |
| `--trace` | Diagnostic | No output |
| `--host-profile` | Diagnostic | No output |
| `--schedule-profile` | Diagnostic | No output |
| `--auto-dialog-ms` | Fixture | No automatic dialog choice |
| `--profile` | Diagnostic | Off |
| `--frame-budget` | Diagnostic | Off; headless with one guest worker only |
| `--control-stdin` | Diagnostic | Off |
| `--record-input` | Diagnostic | No recording; also `ADV_RECORD_INPUT=PATH` |
| `--text-log` | Diagnostic | No output; writes the session's text records (WINE-UNIX-8) as JSON lines, which hold game text and stay local |
| `--text-probes` | Diagnostic | No probes; adds hits of the probes a local file lists to `--text-log` (EXEC-PROBE-1), one `ID IMAGE RVA BYTES TIMING [SPAN [SPAN]]` per line |
| `--help`, `-h` | Diagnostic | Help not shown |

The default-off features above conflict with the default-on rule; each must become default or be removed.

Wine sessions apply the shared engine and diagnostic settings, shader capabilities and cache location,
font files, family substitutions and smoothing, frame and time limits, and audio output selection.
`--report` includes whole-module Vorbis provider selection and callback/decoding counters.
It writes the final stop reason and full guest exit code even on a guest failure;
control snapshots retain `running` until execution stops. Ctrl acceleration uses the shared live key policy for
eligible delays and stays disabled once a child process has been created.
`--cdrom` accepts `.iso`, raw `.bin`/`.img`/`.mdf`, `.cue`, `.ccd`, `.mds` and `.nrg` images and reads
their first data track with the shared ISO9660/Joliet reader. Programs on drive C: keep their paths.
External game folders appear under `Games` on the first free drive from D: onward.
Writes under `Games` go to the original game folder. The drive root is read-only.
`--program` starts another program on the same drives instead of the EXE (WINE-SES-12): a DOS path
on a mounted disc, such as its setup, or a host file. Without an EXE it runs on its own, as a
disc's setup does; `--codepage auto` then reads the program, from its disc when it lies on one. `--install-dir` redirects `C:\Program Files` to the
selected host directory without replacing the prefix's own directory. Children inherit
both mappings; removing settings on the next run restores the prefix namespace.

## Cargo features

The execution engine is AArch64. Platform and device build capabilities such as `gpu` and `media` are described in [building.md](building.md).

`adv-gpu/backend` is enabled by default and provides GPU runtime access. Build scripts use `adv-gpu` with `default-features = false, features = ["precompile"]` for the naga host-shader compiler and binding descriptions without GPU backends or driver dependencies. Host compilation and runtime Metal lowering share their argument-index rules.

Host service CSV diagnostics also count successful guest bodies and ordinary fallbacks per API, with the guest fraction. Guest probes are installed only while host profiling, frame timing or frame-budget diagnostics are active; disabled bodies and fallback jumps contain no counter instructions.

### AArch64 compact window

`ADV_A64_COMPACT_WINDOW=1` runs the iOS guest window layout on other hosts: guests get 2 GiB, the always-accessible alias sits in the window's upper half, and all processes of a family share one window, mapping their memory into it in turn. iOS always uses it. It is read once, before the first window is created.

### AArch64 prepared code pool

`ADV_A64_CODE_POOL_MIB` sets the fixed host-process code pool in MiB (default 512; 128 on iOS, where the JIT debugger prepares every page). It is read once before the first translated guest runs; each process leases 64 MiB. On iOS, a short pool first halves the lease down to 16 MiB; full exhaustion or an invalid/unavailable pool falls back to Tier 0 with a capability warning; other hosts map overflow caches separately. Hosts may call `adv_cpu_a64::prepare_code_pool()` before creating machines to prepare executable memory explicitly.

Tier 0 baseline reports include `tier0_instructions` and `tier0_instructions_per_second` when `--profile`, `--frame-budget`, or the live debugger enables exact retirement counting. Otherwise these fields are null. Rates use total host wall time, including waits, and do not treat REP elements as separately retired instructions. The standalone `adv-cpu-core` example `tier0_baseline` prints synthetic-case JSON lines; `--seconds N` sets each case duration and `--iterations N` sets loop work per run.
