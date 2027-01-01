# Publishing Satellion

Protect main and require review of workflow changes. Before enabling dispatch, create the release environment with required human reviewers, no self approval and a deployment branch rule permitting only main. Restrict workflow modification and environment administration to separate maintainers. The environment name alone does not configure these controls.

Configure environment variables `APPLE_TEAM_ID` and `DEVELOPER_ID_IDENTITY` (full Developer ID Application name). Store the exported signing identity and its password in environment secrets `DEVELOPER_ID_P12_BASE64` and `DEVELOPER_ID_PASSWORD`. Set `DEVELOPER_ID_PROFILE_BASE64` to the encoded Developer ID provisioning profile for the explicit app ID `TEAMID.com.satelliondao.satellion` with access to its own Keychain group. Set `APPLE_ID` and `APPLE_APP_PASSWORD` for notarization. Never commit signing material.

Dispatch publish on a reviewed main commit. Review both build results, dependency checks and the version before allowing signing. Check the notarization result and expected commit again before authorizing publication. The unsigned artifact is for the signing job only. A local development build still uses ad hoc signing. Do not distribute it.

## Checking a download

With GitHub CLI installed, obtain the release checksum file and the package for your platform. Authenticate the checksum file against the expected repository and release workflow, then check the downloaded package against the corresponding line.

```sh
gh attestation verify SHA256SUMS --repo spooky-finn/satellion --signer-workflow spooky-finn/satellion/.github/workflows/publish.yml --source-ref refs/heads/main
sha256sum --check --ignore-missing SHA256SUMS
```

Compare the attested source revision with the intended release commit. Verify that the expected package is listed as OK. On macOS use `shasum -a 256 Satellion-arm64.zip` and compare the full digest. Keep Gatekeeper enabled. An attestation authenticates the workflow output and cannot establish the safety of the reviewed source or runner.
