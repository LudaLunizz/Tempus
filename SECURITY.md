# Security policy

## Reporting a vulnerability

Please report it **privately**, not in a public issue.

Go to the **Security** tab of this repository, choose **Report a vulnerability**, and fill in the form. Only you and the maintainer can see the report.

Can't use the form (for example in a private repository)? Write to hello@ludalunizz.com instead, with "Security" in the subject.

Please include:

- what happens and why you think it is a security problem,
- the steps to reproduce it,
- Tempus version (the commit or release) and your system.

You will get an acknowledgement as soon as I see the report. For a verified problem I aim to have a fix released within about 90 days, and I will tell you if it will take longer. If you want to be credited in the release notes, say so.

## Supported versions

Only the latest release gets security fixes.

## What is in scope

- the data folder (`~/.local/share/tempus`, or `$TEMPUS_DATA_DIR`): its files are encrypted with a key kept in the GNOME keyring, and the photo safe and sealed documents have a password of their own on top;
- the locks: the Argon2id and XChaCha20-Poly1305 code in `src/crypt.rs`, `src/secure.rs`, `src/photos.rs`, `src/stream.rs`, `src/sealed.rs` and `src/cardlock.rs`, and the clipboard wiping;
- the photo safe's video playback (`src/videoplay.rs`): the local server on 127.0.0.1 that serves one decrypted video to the player, which must refuse other users' connections and any other address;
- what Tempus starts or contacts: the `opencode` and `claude` commands of the chat card, and the news (Google News RSS), weather (Open-Meteo) and exchange price requests (`src/exchanges.rs`), and the reading of exchange exports (`src/import.rs`);
- the plugin hook (`src/plugin.rs`), which lets a separately built binary add a card and a page.

## What is not a vulnerability by itself

- Anything that already runs as your user: it can read the unlocked key from the keyring or from Tempus's memory, and the data folder with it. Tempus only protects data at rest and from other users.
- The card locks hide a card; they do not encrypt what is behind it (use the sealed documents for that).
- The text of a chat message is sent to the AI command you picked, which decides what happens to it.
- Swap: decrypted pictures, videos and keys in memory can be paged out to a swap file or partition that is not encrypted. Use encrypted swap or zram.
- What the photo safe's files still show without the password: how many items there are, when each was added, and each one's size rounded up (Padmé, at most about 12 %).

## Disclosure

Please give me the time above before you publish details. When a fix is released I will publish a GitHub security advisory that names the affected versions.
