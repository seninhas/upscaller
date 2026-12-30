# Publishing a release

Pushing a tag such as `v1.0.2` builds everything and publishes it on GitHub
(`.github/workflows/release.yml`). The version in `Cargo.toml` and in
`android/app/build.gradle.kts` (`versionName`; raise `versionCode` too) must match the tag.

Two parts are left out until their keys are set up, once:

| Without | What is missing |
|---|---|
| the update key | Officina and Cubiculum say that a new version exists, but can't install it themselves |
| the phone app's key | the release has no phone app, because Android installs only signed apps |

Keep both keys, and the phone app's password, somewhere safe outside this project. **Whoever has
them can publish updates that your programs trust.** Never commit them.

The commands are for PowerShell, in the project's folder. `gh` is GitHub's command line; sign in
with `gh auth login` first.

## The update key

1. Make the key. The private half goes into the file, the public half is printed.

   ```powershell
   officina update --new-key "$HOME\officina-update.key"
   ```

2. Give GitHub the private half.

   ```powershell
   Get-Content "$HOME\officina-update.key" | gh secret set ED25519_UPDATE_KEY
   ```

3. Give GitHub the public half: run this and paste what step 1 printed.

   ```powershell
   gh secret set OFFICINA_UPDATE_PUBKEY
   ```

The public half is built into the programs. Versions up to 1.0.1 don't have it, so **install the
first signed version by hand**; from then on they can update themselves. A new key means
installing by hand again.

## The phone app's key

Use the key of the app that is on your phones, if you have it. Android updates an app only with
one signed by the same key; with another key the old app has to be removed first, with its pairing
and queue.

1. Only if you have none: make a key. It asks for a password.

   ```powershell
   keytool -genkeypair -keystore "$HOME\nuntius.jks" -alias nuntius -keyalg RSA -keysize 4096 -validity 10000
   ```

2. Give GitHub the key file.

   ```powershell
   [Convert]::ToBase64String([IO.File]::ReadAllBytes("$HOME\nuntius.jks")) | gh secret set ANDROID_KEYSTORE_BASE64
   ```

3. Give it the key's name, which is `nuntius` if you made it in step 1.

   ```powershell
   gh secret set ANDROID_KEY_ALIAS --body nuntius
   ```

4. Give it the password. The command asks for it.

   ```powershell
   gh secret set ANDROID_KEYSTORE_PASSWORD
   ```

   `ANDROID_KEY_PASSWORD` is only needed when the key has a password of its own.

## Phones with an app from before 1.0

Since 1.0 the PC takes only encrypted connections from other devices, and phone apps from before
that can't make them. They say so and need the new app. Until then you can allow unencrypted
connections on your home network, in `officina.toml`:

```toml
[companion]
require_tls = false
```
