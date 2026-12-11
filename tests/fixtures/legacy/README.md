# Synthetic legacy Matrix state

These SQLite files were created with Matrix SDK 0.7.1 (crypto 0.7.2) and
passphrase `legacy-fixture-passphrase`. They contain no real accounts or
credentials. A first loopback sync persisted cursor `legacy-next`. The crypto
store contains a disposable account for `@pokem:spike.invalid`, device
`POKEMPROBE` (Ed25519 `/Gp8WZjDVTRPQNnSxcFMeO+ofxVHd1uipoBywfzLhjk`).

To reproduce the fixture shape with SDK 0.7, restore those synthetic user and
device IDs into an encrypted SQLite client, then sync against a loopback server
returning `next_batch: legacy-next`. Create a v1 Megolm outbound session with
vodozemac 0.7 and save the matching `InboundGroupSession` using
`SqliteCryptoStore::save_changes`, setting the room to `!encrypted:spike.invalid`.
Encrypt a Matrix text message containing `!pokem info` with the outbound session.
`event.json` contains only the encrypted event, not its room key. The test creates
the Headjack JSON envelope with the ephemeral loopback URL at runtime.
