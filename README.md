# Tempus

A dashboard planner for the Linux desktop, written in Rust ([egui](https://github.com/emilk/egui)).
It runs as a normal app: start it from the app menu or the dock, pin it to the dock, and it opens
where you left it (size, screen, maximised). Starting it again brings the open window to the front.
Press F11 to put it fullscreen on a second screen.

<img src="docs/demo.gif" width="860" alt="Tempus dashboard: day, follow-ups, almanac, timer, weather, news and cards you can move">

Everything is local. Your data is JSON in `~/.local/share/tempus`, encrypted with a key kept in
the GNOME keyring. Tempus only goes online for the news (Google News RSS: the country edition you
picked), the weather (Open-Meteo: the town you set, and while you type one, the letters typed so
far to find matching towns), the BTC price (the public market data of the exchange you pick, for
the Trades card), and for the chat messages you send yourself to the AI CLI you picked. No account
or key is needed. Out of the box the news (Belgium, Dutch) and the Trades price are on, so Tempus
goes online as soon as it starts. To stay offline, set the news to *Off*, leave the town empty and
turn the Trades card off in *Settings*.

## What it does

Every part is a card with a title strip, laid out in three columns to start with: almanac, timer
and weather on the left; the selected day above the follow-ups and the Trades card (side by side) in
the middle; news and chat on the right. Each card is a rectangle of its own; place and size them freely:

- **Move**: drag a card by its title strip. A blue preview shows where it lands: on the spot you
  drop it when that is free, else on the nearest free spot of the same size. Drop it on another
  card to swap the two.
- **Resize**: drag any edge or corner of a card, bigger or smaller. Cards never overlap; a
  smaller card leaves empty space (the sky shows through), and edges snap to nearby card edges.
- **Fill a gap**: Ctrl+click a card and it grows into the empty space around it, staying a
  rectangle.
- The layout is saved in `layout.json` (as fractions of the window, so it scales with it) and
  comes back the same. *Settings → Card layout → Reset to the default* puts the three columns
  back.

- **Background**: behind the cards the Milky Way drifts slowly, with twinkling stars and now and
  then a shooting star; the cards are dark glass you see it through. It is drawn by a small
  shader (no image file), at 30 frames a second (a few percent of one CPU core). *Settings →
  Background* has **Milky Way (still)** (a picture, nothing is redrawn while idle) and **Plain**.
  The **Pause sky** button in the top bar stops the movement and keeps the picture exactly as
  it is (no frames are drawn at all, so no GPU cost); press it again to go on. The sky also
  freezes by itself while something else loads the graphics card: at 60 % GPU load or more
  (averaged over 5 s, read from amdgpu's `gpu_busy_percent`) it stops for at least 5 minutes
  and then stays still until the load is back to 40 % or less (averaged over 10 s). Pressing
  the button during such a freeze moves the sky again at once and keeps the automatic freeze off
  for 5 minutes. *Settings → Freeze while the GPU is busy* turns the automatic part off; cards
  that report no load (nouveau, Intel) never freeze by themselves.

- **Almanac**: a small month with a dot under every day that has something (green: entries,
  orange: follow-ups, grey: all done). Hover a day to see what is on it, click it to open it.
  Use ◀ ▶, PgUp/PgDn, ←/→ or the mouse wheel to page through; **Today** jumps back. **Year** (or
  a click on the month name) shows the whole year in the middle.
- **Day**: entries for the selected day (optional time, notes). Tick them off, edit or
  move them to another date.
- **Timer**: a countdown (presets from 1 to 60 minutes, or type minutes or m:ss) with an
  optional label. Pause, +1 min, Stop. When it runs out you get a desktop notification and the
  timer flashes.
- **News**: the 5 top headlines for the country you pick in the list (Google News, refreshed
  every 15 minutes). Click a headline to open it in the browser.
- **Weather**: now, today and the next 3 days for the town or city you set, from Open-Meteo, refreshed
  every 30 minutes. ✏ changes it: type a few letters and pick the town from the list of matches
  ("Paris, Texas, United States"), so the forecast is for that very town; or type a name and press *Set*.
- **Follow-ups**: things you want to check again, with one or more planned dates (once, every N
  days, weeks or months, × times). **Upcoming** lists every planned date in order, with late ones
  in red. **By topic** groups them per follow-up so you can add or remove dates.
- **Chat**: a chat box for [opencode](https://opencode.ai) (default) or
  [Claude Code](https://claude.com/claude-code). Click a name to switch. Each backend keeps its
  own session until you press **New chat**. It runs `opencode run --format json --session …`
  or `claude -p --resume …` in `~/.local/share/tempus/chat-workdir`.
- **Plugin card** (optional): a program built on Tempus's library can add one private card and
  one top-bar page of its own (see `src/plugin.rs`). The stock `tempus` binary has none, so
  this card does not exist unless you build your own binary with a plugin.
- **Photo safe** (top bar → **Photo safe**): private pictures and videos, encrypted, behind a
  password of their own. **+ Add pictures or videos** (or drop the files on the window) stores
  each original byte for byte plus a thumbnail; optionally the originals are deleted once the
  encrypted copy has been read back (a normal delete), together with the desktop's own thumbnail
  of them (`~/.cache/thumbnails`) and their line in the recently used files (a picked link is
  never deleted: that would leave the picture it points to, so it is reported). Albums, a viewer
  (←/→, Esc), **Export** (writes plain copies to a folder you pick) and **Delete**. Pictures:
  JPEG, PNG, WebP, GIF and BMP; phone photos are turned the right way up; a picture over 150
  megapixels (or 30,000 pixels on a side) is refused before it is decoded. Videos: MP4, M4V, MOV,
  MKV, WebM, AVI, 3GP, MPEG, WMV and FLV, up to 64 GiB; they are encrypted in 1 MiB pieces as they
  are read, so a big video never has to fit in memory. **▶ Play** opens the video in mpv (or VLC
  when mpv is not installed) straight from the safe: Tempus decrypts it piece by piece in memory
  and hands it to the player over a secret, random address on 127.0.0.1 (valid while that video
  plays) that only your own user's programs can open; nothing decrypted is written to disk, and
  the player keeps no history of it (its screenshot / snapshot keys save nothing, and the player
  closes if Tempus is killed).
  Thumbnails and the length of a video need `ffmpeg`. While a video plays the safe stays unlocked;
  **Lock** (and streamer mode) stops the video. Locks with the lock time (*Settings*). A forgotten
  safe password cannot be recovered. **Change password** wraps the same key anew: it keeps the
  pictures, but an old copy of `photos/safe.json` (a backup, a sync history) still opens with the
  old password, so a password that leaked is only changed for good where no old copy is left.
- **Sealed documents** (top bar → **🔒 Sealed documents**): private writing, such as a draft
  will or letters for later, behind a password of its own on top of the keyring encryption: the
  keyring and the recovery code alone do not open it. A list of documents with a title and text,
  saved encrypted about a second after you stop typing (the plain text never reaches the disk).
  **🔒 Seal now** saves and wipes the text from memory; it also seals itself after the
  lock time. **Export as text…** writes a plain copy (for printing or copying by hand) to a file you
  pick, mode 0600; delete it when done. **Change password** keeps the documents (it wraps the same
  key anew, so an old copy of `sealed/sealed.json` still opens with the old password). A forgotten
  password cannot be recovered. Note: a document here is not a legally valid will by itself.
- **Card locks** (*Settings → 🔒 Card locks*): put a password on any dashboard card. A locked card
  shows a password field instead of its content and gets a soft gold title strip, so you can see
  at a glance which cards are locked; after unlocking it shows 🔓 and a **🔒 Lock** button, and it
  locks again after the lock time (*Settings*). Removing a lock needs its password. Only an Argon2id
  hash of each password is kept. This hides a card; the data behind it is the normal Tempus data
  (the Almanac still shows dots for a locked Day card's entries). For text that must stay sealed,
  use Sealed documents. The private pages (Sealed documents, Photo safe, and a plugin's page) have
  the same gold tint on their top-bar buttons.
- **Trades** (card + top bar → **📈 Portfolio**): the live BTC price in EUR or USD (every 15 s
  while on screen, with the day's change and a 24 h chart) and your own trade log. The price comes
  from the public market data of an exchange you pick under *Settings → Price from*: Binance,
  Binance.US, Bitstamp, Bitvavo, Bybit, Coinbase, Crypto.com, Gemini, Kraken (the default) or OKX
  (each in the currencies it has a liquid BTC market in). Kraken and Gemini keep only their
  recent daily prices (about two years and one year): with an older first trade the follow-up
  starts there. The log's currency can be changed while the log is empty.
  Type in each buy and sell (date, optional time, price per BTC, amount in BTC or as a total,
  fee, note); **Now** fills in the current price and the fee button the sell fee you set.
  Or **Import exchange export…** (or drop the file on the page): the trade history CSV of your
  exchange. The exchange is found from the file's columns: see [Importing trades](#importing-trades)
  for the exports that are read. Only completed BTC buys and sells in the log's currency are read
  (deposits, withdrawals, other coins and other currencies are left out); a preview shows what it
  adds before anything is imported, and trades already in the log (same trade id, or a hand-typed
  trade with the same date, side, amount and price) are skipped, so importing the same file again
  adds nothing. A fee paid in BTC is counted at the trade's price; a fee in another coin is left
  out and noted on the trade. A copy saved again by a spreadsheet (semicolons, decimal commas) is
  read too.
  The portfolio page shows what you hold, the average buy price (fees included), its worth now and
  after the sell fee, the open result, the break-even price, the result of your sells (average-cost
  method), fees paid, a price chart (24 h to "since my first trade") with your trades as dots, and
  the **Follow-up**: worth against cost at every daily close since the first trade, with your
  trades as dots on the worth line (buys green, sells pink on both charts; point at a dot for
  the trade's date, amount, price, fee and note), with the change over 1 / 7 / 30 days and a
  year, and each trade's result against today's price. Only the market name goes to the
  exchange: no account, no API key, no orders (the export is read from the file).
  **Price alerts** on the card: type a price (`60000`) or a move from the price now (`+5%`,
  `-3%`) and press **+ Alert**. The alert waits for the price to rise or fall to it (the direction
  follows from the price when you set it), then fires once: a desktop notification plus a quiet
  two-note chime (rising for "above", falling for "below"; *Settings → Price alert sound*:
  on/off, 5-60 % volume, **Test**; it plays on the first analog sound card, so it reaches the
  speakers even when the default output is a virtual cable), and the alert stays on the card
  marked as reached, with **Again** to wait for it once more and ✖ to remove it. While an alert
  waits the price is checked every 30 s, also with the window minimised or another page open;
  alerts are saved with the trades. In streamer mode the card shows the price only. The card can
  take a card lock; the Portfolio button then waits for it to be opened.
- **Streamer mode** (*Settings → Streamer mode*): takes a plugin card off the dashboard
  completely, title included, hides the Sealed documents, Photo safe, plugin page and Portfolio
  buttons (the Trades card shows the price only) and the recovery code, and locks them and every
  locked card. It stays on, also after a restart, until you switch it off again in Settings.
- **Encryption**: every data file Tempus saves is encrypted (XChaCha20-Poly1305; the only plain
  files are the lock files, the socket and the two price-alert chime sounds, see *Data files*)
  with a random key kept in the GNOME keyring, so Tempus and the notes start without a password
  while the files, and every backup of them, are unreadable without it. *Settings → Encryption →
  Show recovery code* shows the key as a 52-character code: write it down. If the keyring entry
  is ever lost, Tempus asks for that code instead of starting empty. The Photo safe and the
  Sealed documents have their own password on top of this.
- **Sticky notes**: small borderless notes you can drag to any screen. Each note keeps its
  position, size, colour and text through logouts and reboots. They can show on all workspaces
  and stay on top, and they stay out of the taskbar. Every note runs as its own small process,
  so the notes stay up when the dashboard is closed. The top bar has **+ Sticky note**,
  **Show notes** (hidden ones too) and **Hide notes**. *Settings → Sticky notes* turns them off
  for a desktop that shows its notes another way: the open notes close, the
  note buttons go, and `tempus notes` and the app menu's note actions open none. Turned on
  again, the notes that were open come back. A build with `TEMPUS_STICKY_NOTES=off` starts
  with them off.

## Importing trades

**Import exchange export…** on the Portfolio page (or a file dropped on it) reads the trade history
CSV of these exchanges; the exchange is found from the file's columns, and the preview names it.

| Exchange | Which file |
|---|---|
| Binance | Orders → Spot Order → Trade History → Export (both the current and the older layout) |
| Binance.US | Transaction History → Export (the *Spot Trading* rows) |
| Bitpanda | History → Export CSV (crypto rows only; stocks and metals are left out) |
| Bitstamp | Transaction history → Export, old or new ("RFC 4180") form |
| Bitvavo | Transaction history → Export (also the API field names) |
| Coinbase | Statements → Transaction history (every version since 2021), or Advanced Trade → Fills |
| Crypto.com | The app's `crypto_transactions_record` export (it has no fees) |
| Gemini | Transaction History, saved as CSV (Gemini hands out an .xlsx file) |
| Kraken | History → Export → Trades (`trades.csv`) |
| KuCoin | Spot trade history, order or fill export (also the older layout) |
| OKX | Order centre → Trade history (times taken as UTC) |
| Revolut | Crypto account statement (times are local) |
| Robinhood | `crypto_account_orders` from the data export you ask Robinhood for |

Any other file works when it has a **date** (or date and time), a **side** (buy/sell), an
**amount** in BTC and a **price** per BTC or a **total** (and maybe a **fee**, an **id** and a
**pair** or currency column). Times are taken as UTC unless the file says otherwise (Bitvavo,
Revolut and a list of your own: as written). The layouts follow the exchanges' published columns
and those read by open-source tax tools; an export that changed since may need a fix: open an
issue with the header line (no data rows needed).

## Install (Linux)

Needs Rust 1.95+ ([rustup.rs](https://rustup.rs)) and an X11 or Wayland desktop with XWayland.

```sh
git clone <this repo> tempus && cd tempus
./install.sh                  # build + install for this user, notes reopen at login
./install.sh --no-autostart   # without the login autostart (removes one an earlier install made)
./install.sh --uninstall      # remove (keeps your data)
```

Build only: `cargo build --release`. The binary is `target/release/tempus`.

Release tarballs come with a `SHA256SUMS.txt` signed with
[minisign](https://jedisct1.github.io/minisign/) (key `minisign.pub` in this repo). Download the
tarball, `SHA256SUMS.txt` and `SHA256SUMS.txt.minisig` from the release into one folder with
`minisign.pub`, and check them before you unpack:

```sh
minisign -V -p minisign.pub -m SHA256SUMS.txt && sha256sum -c SHA256SUMS.txt
```

On Debian or Ubuntu the build should need no system `-dev` packages: the X11, Wayland and GL
libraries are loaded at runtime.

## Use

```
tempus                       dashboard where it was last, or bring the open one to the front
tempus --windowed            dashboard in a window this time
tempus --fullscreen          dashboard fullscreen this time
tempus notes [--all]         reopen the saved sticky notes that are not open (--all: hidden ones too)
tempus note --new [--at X,Y]  new sticky note
tempus note <id>             open one sticky note
tempus quit                  close the dashboard and every sticky note (they save first; says how many had to be killed)
tempus --wayland             run as a native Wayland client (window positions are not restored)
tempus -h | -V               help | version
```

Keys: **F11** toggles fullscreen · **PgUp/PgDn** or **←/→** change month · **Ctrl +/−** zoom
(remembered) · **Ctrl+Q** quits · **Esc** leaves a text field.

The window has no separate title bar: the sky runs to the top edge and the top bar is the title
bar. Drag its empty space (or the clock) to move the window, double-click it to maximise, drag
the window edges to resize; the three buttons on the right minimise, maximise and close.

Tempus remembers the window's screen, size, maximised state and fullscreen (F11), and opens
the same way next time. Right-click the icon in the dock or app menu for *Open fullscreen*,
*New sticky note*, *Show all sticky notes* and *Quit Tempus*.

Sticky note header: **+** new note · 🎨 colour · 📌 always on top · ⊞ all workspaces / this one
only · 🔗 (on a grouped note) in the group: Ctrl+drag moves the whole group, click takes it out
(Ctrl+click on any note adds or removes it) · **—** hide (comes back with *Show notes*) · 🗑
delete (asks first). Drag the header to move a note, and the bottom-right corner to resize it.

## Why XWayland

On native Wayland an app cannot place its own windows, so notes could not come back where you
left them. Tempus therefore runs through XWayland when `DISPLAY` is set; GNOME, KDE and most
Wayland desktops provide it. `--wayland` runs natively, but window positions are then not
restored. Only Tempus's own windows go through XWayland: the programs it starts (file
dialogs, the video player, the chat programs) get the Wayland session back. A note or the
dashboard saved on a monitor that is no longer there is moved back onto the desktop.

## Settings

Under **Settings** in the dashboard: the opencode and Claude Code commands (a name on `PATH` or
an absolute path) and an optional model for each, plus zoom (applied when you let go of the
slider), starting fullscreen, background, the automatic sky freeze, streamer mode, the lock time
(1-240 min, *Locks → lock after N min without use*) of the Photo safe, the Sealed documents, a
plugin and unlocked cards, the Trades card (on/off, and the sell fee in percent: your exchange's
taker fee for your volume tier), the price source and the log's currency (*Price from*), the
price alert sound (on/off, volume, Test), the sticky notes (on/off) and their opacity (30-100 %;
the text stays solid), the recovery code, the data folder, and the card locks.

## Data files

| File | Content |
|---|---|
| `planner.json` | entries, follow-ups, settings |
| `chat.json` | chat history (last 400 messages, 8 MiB of text at most), session ids |
| `layout.json` | where the cards are and how big |
| `portfolio.json` | your Bitcoin trades |
| `timer.json` | the running or paused timer |
| `notes/<id>.json` | one file per sticky note |
| `keycheck.bin` | proves the keyring key is the right one for this folder |
| `chat-workdir/` | the folder the chat programs run in |
| `dashboard.lock`, `keyinit.lock`, `dashboard.sock` | the single-instance lock, the key-start lock and the socket a second start talks to (empty or no data; not encrypted) |
| `photos/safe.json` | the photo safe's key, wrapped with its password |
| `photos/index.bin`, `<id>.img`, `<id>.thumb` | list, originals (pictures and videos), thumbnails, encrypted; `.img` and `.thumb` are padded so their size does not give away the original's |
| `sealed/sealed.json` | the sealed documents' key, wrapped with their password |
| `sealed/docs.bin` | every sealed document, encrypted |

All data files except `photos/` and `sealed/` are encrypted with the keyring key; those
two use their own passwords. Not encrypted: the lock files and the socket above, and the two
price-alert chime sounds (`tempus-alert-up.wav`, `tempus-alert-down.wav`, fixed sounds that hold no
data; in `$XDG_RUNTIME_DIR`, or in the data folder when that is not set). A plugin keeps its own
files in the same folder.

Writes are atomic (temp file, then rename). A file that cannot be read is moved aside as
`<name>.damaged-<time>`, never deleted. In `planner.json` and `portfolio.json` one entry,
follow-up, trade or alert that cannot be read is left out instead: the rest loads, and the file
as it was is kept as `<name>.newer-<time>` first. A `timer.json` that cannot be read (no access)
is left as it is. Set `TEMPUS_DATA_DIR` to use another folder (an existing folder that holds
other files but none of Tempus's is left alone: no permission change, no temp-file sweep).

## Hardening

- No core dumps: Tempus sets its core size limit to 0 at start, so a crash cannot leave the
  unlocked key or sealed documents in systemd-coredump's store. Programs it starts inherit this.
- Release builds panic on integer overflow (`overflow-checks = true`) instead of wrapping.
- Wiped reads: the allocator is glibc's, but while the sealed documents or a plugin's secrets are
  read, every freed heap block is zeroed first (`wipe.rs`), so the JSON reader's scratch copies of
  the plain text do not stay behind.
- `unsafe` code only in `boot`, `chat`, `crypt`, `lib`, `quit`, `sky`, `videoplay` and `wipe`
  (syscalls, GL, the allocator), each block with a `SAFETY` comment (clippy
  `undocumented_unsafe_blocks`). All other modules have `#![forbid(unsafe_code)]`;
  `scripts/unsafe-policy.sh` checks this list against the code.
- Binary: PIE, NX, full RELRO and stack probes (rustc defaults on Linux x86-64).
- Dependencies: `scripts/check.sh` runs the whole gate (the `unsafe` policy, tests, clippy with
  warnings as errors and `scripts/security-check.sh`); `scripts/security-check.sh` itself runs
  cargo-deny (RustSec advisories, licences, crates.io only, see `deny.toml`), cargo-audit,
  cargo-about (the release's third-party notices, see `about.toml`), clippy, and lists waiting
  updates, all offline. When cargo-deny and its local advisory database are
  there, `install.sh` refuses to build when a dependency has a known vulnerability (without them
  it builds and says the check was skipped). The release tarball's `install.sh` installs the
  built `tempus` next to it and needs no Rust.

## License

Copyright © 2026 LudaLunizz.

Tempus is licensed under the GNU General Public License, version 3 or any later version (GPL-3.0-or-later, see [LICENSE](LICENSE)).

Release tarballs also hold `THIRD-PARTY-NOTICES.txt`: the licences and copyright lines of the crates,
fonts and C code compiled into the binary, made by cargo-about from `about.toml`.

Contact: hello@ludalunizz.com.
