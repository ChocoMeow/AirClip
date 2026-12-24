# Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

AirClip is open source under the [Apache License 2.0](LICENSE). Official Windows builds are produced by GitHub Actions from this repository and, after SignPath Foundation approval, signed before they are attached to a GitHub Release.

## Team roles

- Committers and reviewers: [ChocoMeow](https://github.com/ChocoMeow)
- Approvers: [ChocoMeow](https://github.com/ChocoMeow)

Each signing request must be approved by an approver. Pull requests from people who are not committers must be reviewed before merge.

## Privacy policy

This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.

AirClip records the selected game window, game audio, and optionally the default microphone to files on the local machine. Diagnostic logs stay next to the executable unless the user shares them.

## What gets signed

Only `AirClip.exe` built from this repository is submitted for signing. The artifact configuration is in [`.signpath/artifact-configuration.xml`](.signpath/artifact-configuration.xml).

Product name and version metadata in the executable must match the release tag, for example tag `v0.1.0` and version `0.1.0`.

## Verify a download

After signing is active, Windows file properties for `AirClip.exe` should show a digital signature from **SignPath Foundation**. You can also run:

```powershell
Get-AuthenticodeSignature .\AirClip.exe
```

`Status` should be `Valid`.
