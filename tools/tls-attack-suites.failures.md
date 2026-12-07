# TLS-Anvil failure classification

This file sorts every TLS-Anvil server-mode failure into two classes: class
(a), a deliberate rustls or m6 choice, and class (b), a defect in m6-http code.
The numbers are the run measured natively on the x86 build host at a63ea79b:
452 templates, 7 fully failed, 1 partially failed, 223 disabled. 8 templates
fail at least one case, and the floor next to this file records 445 of 452.

Two class (b) defects were found and fixed in this batch. The first left the
socket open after a refused first handshake flight. The second dropped the
connection without close_notify on a graceful teardown. Two more class (b)
templates remain: a second message sent during the handshake is answered with
the fatal alert but the socket stays open. Six class (a) templates are rustls
upstream behaviour that m6-http code cannot change.

Table 1 is the 25 first-flight refusals the close-after-alert fix addresses.
Table 2 is the two close_notify templates. Table 3 is the two second-message
handshake templates that remain. Table 4 is the six rustls upstream behaviours.

## Table 1: fatal alert sent, socket left open (class b, fixed)

The accept path pumps the first handshake flight eagerly and used to discard
the error from that pump. rustls had already queued and flushed the fatal
alert, so the peer got the alert and then nothing: the connection stayed in the
table until the read timeout. The fix closes the connection in the accept turn
when the eager pump fails.

| # | test class.method | RFC | what it checks |
|---|---|---|---|
| 1 | rfc6176.ProhibitingSSLv2.sendClientHelloVersionLower0300 | 6176 3 | a ClientHello with legacy_version below 0x0300 is rejected |
| 2 | rfc8422.PointFormatExtension.deprecatedFormat | 8422 5.1 | a point-format extension without uncompressed is rejected |
| 3 | rfc8422.TLSExtensionForECC.onlyInvalidEllipticCurve | 8422 5.1 | a ClientHello offering only unsupported curves is rejected |
| 4 | rfc8422.PointFormatExtension.invalidPointFormat | 8422 5.1 | an invalid point format is rejected |
| 5 | rfc8446.SignatureAlgorithms.doesNotNegotiateObsoleteSignatureAlgorithms | 8446 4.2.3 | obsolete signature algorithms are refused |
| 6 | rfc8446.SupportedVersions.setLegacyVersionTo0304 | 8446 4.2.1 | legacy_version is ignored when supported_versions is present |
| 7 | rfc8446.PreSharedKey.invalidBinder | 8446 4.2.11 | an invalid PSK binder is rejected |
| 8 | rfc8446.SupportedVersions.setLegacyVersionTo0304WithoutSVExt | 8446 4.2.1 | legacy_version 0x0304 without supported_versions aborts |
| 9 | rfc8446.ClientHello.doesNotNegotiateObsoleteNamedGroups | 8446 B.3.1.4 | obsolete named groups are refused |
| 10 | rfc8446.SignatureAlgorithms.omitSignatureAlgorithmsExtension | 8446 4.2.3 | a certificate handshake without signature_algorithms is rejected |
| 11 | rfc8446.SupportedVersions.supportedVersionsAbsentOnlyUnsupportedLegacyVersion | 8446 4.2.1 | no supported_versions plus an unsupported legacy_version aborts |
| 12 | lengthfield.ClientKeyExchange.clientKeyExchangeLength | none | a ClientKeyExchange with a modified length is rejected |
| 13 | lengthfield.extensions.SupportedVersionsExtension.supportedVersionsListLength | none | a supported_versions list with a modified length is rejected |
| 14 | lengthfield.extensions.ALPNExtension.alpnExtensionLengthTLS12 | none | an ALPN extension with a modified length is rejected |
| 15 | lengthfield.extensions.ExtendedMasterSecretExtension.extendedMasterSecretExtensionLengthTLS13 | none | an extended master secret extension with a modified length is rejected |
| 16 | lengthfield.extensions.PaddingExtension.paddingExtensionLengthTLS13 | none | a padding extension with a modified length is rejected |
| 17 | lengthfield.Hello.helloSessionIdLengthTLS12 | none | a session id with a modified length is rejected |
| 18 | lengthfield.Hello.helloSessionIdLengthTLS13 | none | a session id with a modified length is rejected |
| 19 | lengthfield.extensions.HeartbeatExtension.heartbeatExtensionLengthTLS13 | none | a heartbeat extension with a modified length is rejected |
| 20 | lengthfield.extensions.HeartbeatExtension.heartbeatExtensionLengthTLS12 | none | a heartbeat extension with a modified length is rejected |
| 21 | lengthfield.extensions.KeyShareExtension.keyShareEntryListLength | none | a key share entry list with a modified length is rejected |
| 22 | lengthfield.extensions.PreSharedKeyExtension.preSharedKeyExtensionIdentityListLength | none | a PSK identity list with a modified length is rejected |
| 23 | lengthfield.extensions.ECPointFormatExtension.pointFormatExtensionLength | none | a point format extension with a modified length is rejected |
| 24 | lengthfield.extensions.RenegotiationExtension.renegotiationExtensionLengthTLS12 | none | a renegotiation extension with a modified length is rejected |
| 25 | lengthfield.extensions.SignatureAndHashAlgorithmsExtension.signatureAndHashAlgorithmsExtensionLengthTLS13 | none | a signature and hash algorithms extension with a modified length is rejected |

Each of these sends a ClientHello that rustls rejects with a fatal alert. The
alert now goes out, and the connection now closes in the same turn. The fix is
in `m6-http/src/http11.rs` `accept_on`, and the regression test is
`m6-http/tests/tls_fatal_alert.rs`
`a_failed_handshake_closes_after_its_fatal_alert`.

## Table 2: no close_notify on teardown (class b, fixed)

m6-http dropped the TCP connection without close_notify, and it did not close
when the peer sent close_notify first. The teardown path now calls rustls's
`send_close_notify` and drains the bytes with a bounded, non-blocking write,
and a peer's close_notify is read as end-of-stream and answered. After a fatal
alert from either side the socket drops alone, with no close_notify, per RFC
8446 section 6.2.

| # | test class.method | RFC | what it checks | the fix |
|---|---|---|---|---|
| 26 | tls12.rfc5246.AlertProtocol.closeNotify | 5246 7.2.1 | the server sends close_notify and closes after the peer's | `close_one` in `m6-http/src/http11.rs` calls `send_close_notify` and flushes before the FIN, and the h1 and h2 read paths treat a TLS reader EOF as end-of-stream |
| 27 | tls13.rfc8446.AlertProtocol.sendsCloseNotify | 8446 6 | the server sends close_notify before closing its write side | same as 26 |

## Table 3: a second message during the handshake (class b, still failing)

These two tests send a valid ClientHello and then a second message the
handshake state machine forbids: a Finished as the next message, or a second
ClientHello. rustls raises and flushes the fatal alert, but the socket stays
open. The close-after-alert fix in Table 1 covers a refusal of the first flight
in the accept turn. A refusal raised on a later handshake turn still leaves the
socket open, so these two remain.

| # | test class.method | RFC | what it checks | result |
|---|---|---|---|---|
| 28 | tls12.statemachine.StateMachine.beginWithFinished | none | a handshake that begins with Finished is rejected | fully failed |
| 29 | tls12.statemachine.StateMachine.secondClientHello | none | a second ClientHello during the handshake is rejected | one of eight cases failed, the rest pass |

## Table 4: rustls upstream behaviour (class a)

These six failures are in rustls 0.23, not in m6-http code. m6-http builds a
default `rustls::ServerConfig` and changes nothing these tests exercise, so
there is no m6-http change that would move them.

| # | test class.method | RFC | what it checks | why rustls does not pass |
|---|---|---|---|---|
| 30 | tls12.rfc5246.Resumption.rejectResumptionAfterFatalPostHandshake | 5246 F.1.4 | a session ended by a fatal alert must not resume | rustls's default session store does not invalidate a session on a fatal alert |
| 31 | tls12.rfc5246.SignatureAlgorithms.ecdsaNoSignatureAlgorithmsExtension | 5246 7.4.1.4.1 | without signature_algorithms the server assumes sha1,ecdsa | rustls requires signature_algorithms and disables SHA-1, so it sends handshake_failure |
| 32 | tls13.rfc8446.KeyUpdate.respondsWithValidKeyUpdate | 8446 4.6.3 | the server answers update_requested with its own KeyUpdate | rustls 0.23 has no KeyUpdate send support |
| 33 | tls13.rfc8446.KeyUpdate.appDataUnderNewKeysSucceeds | 8446 4.6.3 | the receiver updates keys and reads app data under them | rustls 0.23 has no KeyUpdate send support |
| 34 | tls13.rfc8446.ClientHello.invalidLegacyVersion_ssl30 | 8446 4.1.2 | legacy_version 0x0300 or less must abort with protocol_version | rustls reads supported_versions and ignores legacy_version, so the handshake completes |
| 35 | tls13.rfc8446.RecordLayer.zeroLengthRecord_Finished | 8446 5.1 | zero-length inner plaintext must abort with unexpected_message | rustls does not detect a zero-length inner plaintext, so it either completes the handshake or sends nothing |
