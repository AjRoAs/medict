# DESIGN.md

Design rules for the Medict UI, taken from the interface as it is built in `crates/medict-app/ui/`.
Read this before adding or changing anything in a `.slint` file.

- Values live in [`theme.slint`](crates/medict-app/ui/theme.slint) and [`settings/widgets.slint`](crates/medict-app/ui/settings/widgets.slint). If this file and the code disagree on a value, the code wins: fix this file.
- Where the code breaks a rule today, it is listed in [Known deviations](#known-deviations). Do not copy those; new code follows the rule.

## Principles

1. **Quiet tool.** Medict runs next to the user's real work. Neutral surfaces, one accent, no decoration, no gradients.
2. **Light and dark.** Light by default; the "Dark mode" setting (`Glass.dark`) changes every window at once. `GlassBackdrop` passes it on to the std widgets. The overlay and the wizard rail are dark in both modes.
3. **Glass, with hairlines.** On Windows the surfaces are translucent over a blurred picture of what is behind the window ([Glass](#glass)); elsewhere they are opaque. Structure comes from 1px borders and dividers. Shadows only mark something raised: a selected tab or segment, a toggle knob, a popup.
4. **State is never colour alone.** Pair it with text, an icon, a shape or a weight change.
5. **Reuse before drawing.** Look in `theme.slint`, then `settings/widgets.slint`, then `std-widgets`. A control used by two windows belongs in `theme.slint`.

## Colour

Use `Theme.*` tokens by role, never by how they look. Add a token instead of a new hex literal.

| Role | Token |
|---|---|
| `Window.background` (always opaque) | `window` |
| Hover on `surface`, disabled button, keycap, read-only field | `ground` |
| Side rail, bottom bar, segmented track, neutral badge | `rail` |
| Cards, header bars, buttons | `surface` |
| Popups (what floats over other content) | `popup` |
| Card border | `card-border` |
| Separator between regions, empty progress track | `line` |
| Separator inside a card | `divider` |
| Border of a control or popup | `control-border` |
| Primary text, icons | `text` |
| Secondary text, unselected options, toolbar glyphs | `text-2` |
| Hints, captions, metadata, disabled text | `muted` |
| Fill of primary action, switch, progress | `accent` (`accent-hover`, `accent-pressed`, `accent-disabled`) |
| Accent as text or glyph | `accent-ink` |
| Accent as outline: focus ring, selected card | `outline` |
| Dark fill under white ink in both modes | `strong` |
| Selected or checked background, text selection | `accent-soft` |
| Good or done | `ok` (dot), `ok-soft` + `ok-text` (badge) |
| Caution, doubtful words, confirmation bar | `warn-soft` + `warn-text` |
| Error or destructive action | `danger`, `danger-soft`, `danger-line`, `danger-text` |
| Live recording, and nothing else | `record` |

- **One accent.** Teal means "act here" or "this is selected". Do not use it as decoration.
- **`record` is not `danger`.** Red `record` says the microphone is open. Errors and deletions use `danger*`.
- **Soft pairs stay together:** `*-soft` background with its `*-text` ink. On `accent-soft`, badges use `accent-ink`.
- White (`#FFFFFF`) is the ink on `accent`, `record` and dark surfaces.

| Role | Token |
|---|---|
| Hover on `rail` (tabs, segments, list rows) | `hover` |
| Pressed neutral button | `pressed` |
| Soft control border (keycap, unchecked `RadioCard`) | `soft-border` |
| Toggle track, off | `track-off` |

### Glass

`src/glass.rs` takes a small blurred picture of the desktop, without the window itself, when the window is activated or starts moving, and shows the part behind it. Each window has `GlassBackdrop` first and `WindowButtons` last (`frame.slint`), sets `no-frame: Glass.titlebar`, and leaves `Glass.bar` (36px) free at the top: that strip drags the window, so it holds no controls.

- The tokens change with `Glass.on` and `Glass.dark`: write `Theme.*` and every look works. A new token needs its light and dark values, and a translucent one its opaque values too.
- Neutral tints are ink (`#15191E` with alpha; white in dark mode) and surfaces are white with alpha, over one `veil`. Do not stack `surface` on `surface`.
- What floats over content uses `popup`, and soft status colours (`warn-soft`, `danger-soft`) stay opaque.
- Text must reach 4.5:1 in the worst case: light mode over a black desktop, dark mode over a white one. `FLOOR` and `DIM` (`glass.rs`) bound the picture: check the contrast again if they, `veil`, `rail` or `surface` change.
- The overlay has no blur: it appears as dictation starts, and must not wait for a picture.

## Typography

The system font, at 14px (`default-font-size: 14px` on every app window). Do not set `font-family`, except `Consolas` for raw bytes and the notepad's font choice.

| Use | Size | Weight |
|---|---|---|
| Page or wizard step title | 26px | 700 |
| Title inside a card (profile, device) | 18px | 600 |
| Wordmark | 17px | 700 |
| Item title (model, person) | 14px | 600 |
| Live text in the overlay, About title | 15px | 400 / 600 |
| Row label | 14px | 500 |
| Block title, radio card title, primary button | 14px | 600 |
| Body, button | 14px | 400 / 500 |
| Hint, description, section title, segment, pill | 13px | 400 / 600 / 500 |
| Badge, metadata, field caption, range | 12px | 600 / 400 |
| Sidebar caption, version, small keycap | 11px | 400 / 600 |

- Weights are 400, 500, 600 and 700 (700 for page titles, the wordmark and small glyphs). Selecting an option moves it from 500 to 600.
- 11px is the minimum.
- Prose and labels use `wrap: word-wrap`. Names that come from data (models, profiles, applications) use `overflow: elide`.
- No all-caps. Letter spacing only on `SectionTitle` (0.4px) and the wizard step counter (0.6px).

## Layout

### Spacing

Pick from the steps in use; do not invent in-between values.

| Step | Use |
|---|---|
| 2px | Label to its hint |
| 4px | Icon buttons in a group |
| 6px | Title to subtitle, field label to field, toggle to its label |
| 8px | Buttons in a row, badges |
| 10px | Section title to card, items in a list, icon to text |
| 12px | Groups in a toolbar or bar |
| 14px, 16px | Blocks inside a card or wizard step |
| 18px | Settings groups inside one card |
| 20px, 24px | Between page sections (24px for pages made of setting rows) |

### Padding

| Container | Padding |
|---|---|
| `SettingRow` | 14px vertical, 20px horizontal |
| Card with free content | 18px vertical, 20px horizontal |
| Editor section (profile card) | 18px vertical, 24px horizontal |
| Settings page | 28px top, 40px left, 16 + 24px right (scrollbar between), 32px bottom |
| Wizard page | 36px, 24px bottom |

### Corners

Rounder means bigger container. Pills and circles use half their height.

| Radius | Use |
|---|---|
| 6px | Toolbar buttons, keycaps, word chips |
| 8px | Buttons, sidebar tabs, popups, inline notes |
| 10px | `RadioCard`, segmented track, error bars, list rows, the notepad's editor card |
| 12px | `Card` |

### Borders

1px by default. 1.5px in `accent` marks the selected or recommended card.

### Control sizes

| Control | Size |
|---|---|
| `Btn`, segment | 36px high |
| `Btn` with `small`, filter pill | 30px high: only in dense lists and cards (Models page) |
| `IconBtn` | 34 × 30px |
| Notepad toolbar button | 30 × 28px |
| `Toggle` | 44 × 24px |
| Sidebar tab | 40px high |
| `Badge` | 22px high |

## Icons

- Use `Icon`: SVG path data on a 24 × 24 grid, stroke only, round caps. No icon fonts, no emoji, no bitmaps for controls.
- 18px with a 1.8px stroke by default; 16px or 14px with 2px when small.
- An icon is decorative (`accessible-role: none`). Its button carries the name in `accessible-label`.
- An icon-only button needs a `Tooltip` too, unless it is a universal transport control (play, pause, stop, seek).
- The same meaning keeps the same path. Copy it from where it is already used.
- Use `LogoMark` for the blue medict microphone with its medical cross and waveform. Keep its original colours on both themes.
- `settings/devices.slint` shows the dictation microphone with a drawing from `assets/devices/` and marks its buttons on top: white for a SpeechMike, black for a SpeechMike Premium, the Nuance one for any PowerMic, and `dictaphone.svg` for the rest or several at once. Buttons the drawing lacks go below as keys. The page uses its own copy of `dictaphone.svg` and `logo.svg` (`site/img/`). `assets/devices/detailed/` holds richer versions the app does not use.

## Components

| Need | Use |
|---|---|
| Action | `Btn`; `primary` for the main one, `danger` for a destructive one |
| Action with no room for text | `IconBtn`, inside `TipIconBtn` when it needs a tip |
| On or off, applied at once | `Toggle` |
| Choose one of 2 to 4 short options | `Segmented` |
| Choose one of 2 options that need explaining | `RadioCard` |
| Choose one from a longer or variable list | `ComboBox` |
| Number in a range | `SpinBox`, with the range shown |
| Option inside a form that is submitted | `CheckBox` |
| Status or property of an item | `Badge` |
| Shortcut | `Keycap` |
| Setting | `SettingRow` inside a `Card`, with a `Divider` between rows |
| Failed action in settings | `ErrorBar` |

`std-widgets` is for `ComboBox`, `LineEdit`, `TextEdit`, `SpinBox`, `CheckBox` and `ScrollView`. Do not use its buttons, switches or tabs: they cannot take the accent colour.

### Buttons

- One `primary` per card, dialog or window footer.
- The label is a verb, or a verb and its object: "Download", "Save profile".
- In a footer, the main action goes on the right. A destructive or back action goes on the far left.
- A `danger` button is outlined with red text. It is never filled.

### States

Every interactive component defines all of these:

| State | Neutral | Primary | Flat (toolbar, rail) |
|---|---|---|---|
| Rest | `surface` + `control-border` | `accent` | transparent |
| Hover | `ground` | `accent-hover` | `ground` on white, `hover` on `rail` |
| Pressed | `pressed` | `accent-pressed` | `hover` |
| Selected | `accent` border | n/a | `accent-soft` + `accent`, or `surface` on `rail` |
| Disabled | `ground` + `muted` text | `accent-disabled` | `muted` glyph |
| Focus | 2px `accent` ring | same | same, drawn inside |

- The ring sits 3px outside buttons and toggles, and on the edge of larger or packed controls.
- Clickable things use `mouse-cursor: pointer`.

### Destructive actions

Confirm in place, not in a modal window. The first click swaps the button for a `danger` confirmation that names the act ("Delete?", "Delete everything?") next to a way out ("Keep", "Cancel"). In the notepad, the question goes in a `warn-soft` bar under the header. If it cannot be undone, say so in the hint.

### Progress and errors

- A download shows a 6px `accent` bar with its percentage, and a "Cancel" button.
- Transcribing has no known length: three bouncing dots, never a fake percentage.
- An error says what failed in translated text, then the technical detail. It appears in the window where the action was taken.
- Background failures are a `Notice`. Core sends the code; `NoticeText` in `notice.slint` holds the title.
- An empty list says so in a `Hint` ("Nothing matches this search and these filters.").

## Motion

Motion shows a state change or a live signal, nothing else.

| What | Timing |
|---|---|
| Live level, pressed device button, microphone border | 60 to 90ms |
| Toggle, pill resize | 150 to 160ms, `ease-out` when something moves |
| Progress bar | 200ms |
| Notice fading out | 500ms |

Page changes and hover are instant. Endless animations run only while their window is on screen and the state lasts.

## Accessibility

- A custom control sets `accessible-role`, `accessible-label` and `accessible-action-default`, plus `accessible-checked` or `accessible-enabled` where they apply.
- It also has a `FocusScope` (Space and Enter activate; the arrow keys move in a `Segmented`) and a visible focus ring. The one exception is the wizard's dictate button, which must leave the focus in the text box so the dictation lands there.
- Text has at least 4.5:1 contrast. Measured: `text` on `surface` 17.7, `text-2` on `rail` 8.2, `muted` on `rail` 5.2, white on `accent` 6.0, `accent` on `accent-soft` 5.2, white on `record` 4.9. Anything lighter than `muted` is not a text colour on a light surface.
- A control that shows its state by its outline or fill needs 3:1 against what is behind it.

## Text

- Every user-facing string goes through `@tr("...")`, with the English text as the msgid and an entry in every `.po`. Product names, language names ("Español", "English") and units are the exception.
- Sentence case: "Data and privacy", not "Data and Privacy". Notice titles (`notice.slint`) are the exception: they use title case. The app is always "medict", in lower case.
- Plain words about what happens to the user, not how it works inside. A hint says what the setting does or when to use it, in one or two sentences.
- Spanish addresses the user as "tú".
- Use the `…` character, not three dots: for work in progress, and for an action that opens more questions ("Export…").
- Join metadata with a middle dot: `"  ·  "`.
- Leave room: Spanish runs longer than English. Size buttons from their text and let labels wrap.
- State privacy where it matters, as a fact: "Your audio never leaves this computer".

## Surfaces

### Settings window

1220 × 760px, at least 900 × 520px. A 240px `rail` sidebar, a hairline, and one scrolling page. The sidebar starts with the person who dictates (avatar, name and mode): it opens the list of people to switch, or add one. "My profile" comes next, then the pages that are the same for everyone on this computer, the privacy line and the version.

A page is a `PageHeader` (title and one-line subtitle), then sections: `SectionTitle` above a `Card`. Settings apply at once: there is no Save button.

**My profile.** A profile is a person, not a kind of dictation. What is theirs (language, model, microphone, shortcut, LoRAs, words, what medict learns from them) is on this page and changes with the person. How the text is written goes in their modes.

**Models.** The page has the whole height: search, filters and the list; the chosen model in a 360px drawer on the right; and, while something is downloaded, a bar on `rail` with each download and the speed over the last minute.

- Models and LoRAs share the list, as cards or rows, in two groups: on this computer, and available. A LoRA has a row for each model it is for, and a badge says it is one.
- A model is used by one button, because there is one at a time. A LoRA has a `Toggle`, because several can be on.
- When the page is too narrow for both, the drawer covers the list.

### Wizard

780 × 620px, at least 680 × 520px, on `surface`. A 220px dark rail (`#0E3B40`, with `#B8D3D6` secondary text) lists the steps. Each step has a counter, a title, a short body and one task. Back is on the left of the footer, Next on the right. The rail colours belong to the wizard only.

### Notepad

760 × 580px, at least 560 × 360px. From top to bottom:

1. Header on `surface`: dictate button, level, destination, mode, document actions, and Send as the only text `primary`.
2. Confirmation bar, when there is a question.
3. Editor card with its toolbar. The border turns `accent` while the editor has the focus.
4. Doubtful words, when there are any.
5. Bottom bar on `rail`: counts, draft state, playback, always on top.

The dictate button is the floating microphone (`DictationFace`): the same 40px dark circle, green halo at rest, spectrum glow while recording and three dots while busy.

### Vocabulary and prompts

1120 × 780px, at least 900 × 560px. Opened from My profile in Settings. The only place where vocabulary, contexts and instructions are edited.

- Header on `surface`: title, what the chosen model accepts, and the model picker. The picker changes what the window shows, not the model that dictates; a badge says whether it is the one in use.
- Profiles on a 190px `rail`, three tabs in the middle (vocabulary, context, instruction), and on the right a preview of what the model receives.
- Each tab has a status line under its name. A tab the model ignores stays open and editable, and a `warn-soft` bar says so.
- The preview lists what does not fit. Show a token meter only when the count comes from the model's own tokenizer, never an estimate.
- Changes are a draft: Discard and Save sit in a footer on `rail`.

### Text format

1120 × 800px, at least 1040 × 560px so the four tab names fit, with the same frame as Vocabulary and prompts (`editor.slint`). Opened from My profile in Settings. The only place where punctuation, dictated commands, capitals, numbers, replacements and fillers are edited.

- Four tabs: punctuation, numbers, replacements, cleanup. Every option works with every model: medict does what the model can't, and a line under the choice says who does it.
- The user's own commands and replacements are rows edited in place, above medict's read-only lists. A built-in command replaced by one of the user's is `muted`, like one the mode doesn't follow.
- Say only what is known of the model (`format_support`). Leave out a switch that a model gets wrong: Canary takes a request for digits and answers with no text.
- The right side runs medict's own rules over an editable sample. Changed words are bold, never only coloured, and a badge per task says who does it: the model, medict or nobody (`warn-soft`).

### Overlay

The floating microphone starts at bottom centre. A 48px target handles click to toggle, drag to move and right-click for the menu (which also anchors a field, disables medict or closes the icon), without taking focus. Sizes here are for the medium icon; small is 0.75 and large 1.5 times that (`icon_scale`), and bubbles keep their size. The halo and bubble pass clicks through to the document. On Wayland there is no floating microphone (the tray shows the state and notices become desktop notifications), so never put information only here.

- Visible unless the user closed it or the dictation notepad is open. While medict is disabled it stays, grey and crossed out. A 40px microphone has a 48px green standby halo that swells softly to 56px every 3s, at 20 frames a second because it is on screen all day. During recording the red and amber glow follows the microphone spectrum within a 104px square. Its intensity and shape update with each audio frame. Processing replaces the microphone with three dots.
- The 540 × 280px window reserves space on the side facing into the work area for a speech bubble with a 14px radius. Notices use 320 × 40px and live text grows to 420 × 160px.
- It floats over any application, so it has its own dark palette: `#15191ef5` background, `#ffffff40` hairline, white text, `#ffffffd9` italic for text that may still change, `#49df98` for standby and `#ff5344` for recording, `#f5b83d` for notices. The static colours stay in `overlay.slint`. The live glow comes from `src/overlay/corona.rs`.
- A notice stays for 4s, including its 500ms fade.

### New version

640 × 560px, at least 600 × 420px. It opens by itself, so it never takes the focus nor appears during a dictation. What breaks goes first, on `warn-soft` only if something does; then what is new. In the footer, "Skip this version" on the left, and "Update on quit" and "Update now" (`primary`) on the right.

### Tray

- The idle icon uses the full-colour medict mark. Recording, transcribing and warnings use light glyphs on a dark taskbar and dark glyphs on a light one.
- The warning badge only marks the idle icon. The tooltip carries the notice title.
- Order: the dictation action, then profile, mode, notepad and anchor, a separator, Settings, Disable/Enable medict, Quit.
- While disabled the icon stays idle and the tooltip says so.

## Known deviations

The current code breaks these rules. Do not copy them. Fixing one is a change of its own: do it when asked, not in passing.

**Accessibility**
- No keyboard focus: sidebar tabs (`settings/window.slint`), `FilterPill` (`settings/models.slint`), `CopyRow` and the doubtful-word chips (`notepad.slint`), and the "Other models" link (`wizard.slint`).
- Under 3:1 on white: the toggle track when off (1.8, only without glass) and the unchecked `RadioCard` ring `#9AA4AE` (2.5).

**Behaviour**
- Confirmation order varies: `prompts.slint` puts the destructive button first; the settings pages put it last.

**Colour**
- One-off literals that should be tokens or reuse one: `#C9D0D7` (`settings/devices.slint`), and `#C98A00`, `#BC2C28` and `#A82522` (`notepad.slint`).

**Components**
- `Progress` (`settings/models.slint`), `Hint`, `Card` and `Divider` (through `settings/widgets.slint`) are imported by the wizard from the settings folder.
- `FilterPill` fills with `text` when selected, unlike every other selected state, and `ButtonChip` (`settings/devices.slint`) has a glow when pressed.
- `settings/devices.slint` puts 22px between sections instead of 20px or 24px.

**Text**
- Three dots instead of `…` in "Transcribing..." and "Press the new shortcut...".
- Title case in "Start Dictation" and "Stop Dictation" (`tray.slint`).
- The Spanish catalog mixes "tú" with "usted" ("Haga clic en el campo ahora…"), and translates "Start dictation" as both "Empezar" and "Iniciar", and "Stop dictation" as both "Parar" and "Detener".

**Fonts**
- `Georgia` and `Consolas` are set by name. `Consolas` ships with Windows only, so macOS and Linux get whatever Slint falls back to.
