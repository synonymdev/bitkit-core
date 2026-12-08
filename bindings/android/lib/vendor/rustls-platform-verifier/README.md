# Android TLS verifier classes

`rustls-platform-verifier.jar` holds the Android classes of
`rustls-platform-verifier` 0.7.1 (`rustls-platform-verifier-android` 0.2.0),
built from the upstream `v/0.7.1` tag with one change, the one Paykit v0.1
ships in `paykit-rs` (`vendor/rustls-platform-verifier-android`):

- only `CertPathValidatorException.BasicReason.REVOKED` is reported as a revoked
  certificate;
- an undetermined revocation status, or Android's missing-CRL error
  (`No CRLs found for issuer `), is logged and treated as a soft failure, as
  the verifier's `PKIXRevocationChecker.Option.SOFT_FAIL` policy intends;
- any other validator error is reported as `UnknownCert`.

Upstream fixed the same bug
([rustls-platform-verifier#221](https://github.com/rustls/rustls-platform-verifier/issues/221))
by shipping a network security config that allows plain-HTTP CRL downloads.
That config lives in the upstream AAR's manifest, which a jar bundled in these
bindings cannot carry, and it would replace an app's own config, such as a
debug build's cleartext setting.

The missing-CRL message is Bouncy Castle wording, not a stable API. If Android
changes it, the error is reported as `UnknownCert` instead of being accepted.

To reproduce the jar, apply the patch to the upstream tag and build from its
`android` directory, then take `classes.jar` from the release AAR:

```sh
git apply android-revocation-soft-fail.patch
./gradlew testReleaseUnitTest assembleRelease
```

Upstream licenses the verifier under MIT or Apache-2.0. Its license texts,
copied from the same tag, are in `licenses/META-INF/rustls-platform-verifier/`,
which the build ships as Java resources in the package.

SHA-256 of `rustls-platform-verifier.jar`:

```text
de2b0e4254c8099257914d788bae1224718e20455e0f8fcb499ab48dd6a75cc6
```
