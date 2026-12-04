// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use cratonvm_native_api::{NativeKind, NativeMethodRegistry};
use cratonvm_types::Value;

/// The two Windows-JDK natives of `sun.net.www.protocol.http.ntlm.NTLMAuthentication`.
///
/// `NTLMAuthentication.<clinit>` evaluates `isTrustedSiteAvailable()` (a static
/// initialiser, so an unbound native is an `UnsatisfiedLinkError` out of
/// `Class.forName` on the first HTTP 401 whose challenge list makes
/// `NTLMAuthenticationProxy` load the class). HotSpot's `libnet`
/// (`NTLMAuthentication.c`) answers by initialising COM and probing the Internet
/// Explorer zone manager; the answer only matters when the process opts into
/// `jdk.http.ntlm.transparentAuth=trustedHosts`, because the JDK's default mode
/// is `DISABLED` and `isTrustedSite(URL)` then returns false without asking.
///
/// This VM has no zone-manager integration, so it reports the truth: the
/// trusted-site service is NOT available, which makes `isTrustedSite(String)`
/// answer false and leaves the default mode byte-identical to HotSpot. A caller
/// that sets `trustedHosts` gets "no host is trusted" (no transparent
/// credentials are ever sent), the safe direction. `isTrustedSite0` is
/// registered too so the class has no unbound native, but is unreachable while
/// `isTrustedSiteAvailable()` is false. Both targets carry `ACC_NATIVE` in the
/// image, so this is a `Bridge` the jdk-only ratchet already counts as
/// adjudicated; nothing here is a synthetic stub.
///
/// What would let `trustedHosts` work: a `urlmon` `IInternetSecurityManager`
/// `MapUrlToZone` call behind `isTrustedSite0`, and `true` here.
pub(super) fn register_ntlm_trusted_site_natives(r: &mut NativeMethodRegistry) {
    const NTLM: &str = "sun/net/www/protocol/http/ntlm/NTLMAuthentication";
    r.register(
        NTLM,
        "isTrustedSiteAvailable",
        "()Z",
        |_c, _a| Ok(Some(Value::Int(0))),
        NativeKind::Bridge,
    );
    r.register(
        NTLM,
        "isTrustedSite0",
        "(Ljava/lang/String;)Z",
        |_c, _a| Ok(Some(Value::Int(0))),
        NativeKind::Bridge,
    );
}
