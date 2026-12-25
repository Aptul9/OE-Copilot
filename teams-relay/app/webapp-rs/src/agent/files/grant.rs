//! The gate of a file send: the delegated Graph grant of an account, checked against that account. A provider
//! authorized for this tenant and account (`Delegated`, the Teams sign-in of `provider.rs`) returns the identity and the
//! scopes the authorization granted next to an opaque access token, which is never read here. The sign-in is never changed
//! and Graph is not contacted without a grant.

use super::{FR, FileFail, Reason};
use crate::agent::http::{Http, json_or_empty, send};
use crate::state::LightSignIn;
use serde_json::Value;

const ME_DRIVE: &str = "https://graph.microsoft.com/v1.0/me/drive?$select=id,driveType,owner";
const FILES_SCOPES: [&str; 2] = ["Files.ReadWrite", "Files.ReadWrite.All"];

/// What an authorization of the application returned: who it was granted to, the scope names of the response, and the
/// opaque access token.
#[derive(Clone, Debug, PartialEq)]
pub struct Authorized {
    pub tenant: String,
    pub client: String,
    pub oid: String,
    pub scopes: Vec<String>,
    pub token: String,
}

/// Where the grant of an account comes from: a delegated authorization of the application for its tenant and account.
/// A refusal is a reason, never a sign-out.
pub trait Delegated {
    fn authorized(&self) -> impl std::future::Future<Output = FR<Authorized>>;
}

/// The account the grant must belong to; `oid` is the account's own object id, unknown until its identity was read.
pub struct Account<'a> {
    pub tenant: &'a str,
    pub client: &'a str,
    pub oid: Option<&'a str>,
}

/// An access token that holds the file scope for this account; scopes: the granted names, for the gate report.
#[derive(Clone, Debug)]
pub struct Grant {
    pub token: String,
    pub scopes: Vec<String>,
}

/// Checks the grant in the order of the design: sign-in flags, account, authorization, binding, scope, drive.
pub async fn check(provider: &impl Delegated, http: &Http, sign_in: &LightSignIn, who: &Account<'_>) -> FR<Grant> {
    if sign_in.mcas == Some(true) {
        return Err(FileFail::new(Reason::Mcas, "session control"));
    }
    if sign_in.broker == Some(true) {
        return Err(FileFail::new(Reason::SharedAccount, "shared broker"));
    }
    let oid = who.oid.filter(|o| !o.is_empty());
    let (Some(oid), false, false) = (oid, who.tenant.is_empty(), who.client.is_empty()) else {
        return Err(FileFail::new(Reason::Binding, "account unknown"));
    };
    let a = provider.authorized().await?;
    let bound = [("tenant", a.tenant.eq_ignore_ascii_case(who.tenant)), ("oid", a.oid.eq_ignore_ascii_case(oid)), ("client", a.client == who.client)];
    if let Some((name, _)) = bound.iter().find(|(_, ok)| !ok) {
        return Err(FileFail::new(Reason::Binding, *name));
    }
    if a.token.is_empty() || !a.scopes.iter().any(|s| FILES_SCOPES.contains(&s.as_str())) {
        return Err(FileFail::new(Reason::NoGrant, "scope"));
    }
    drive(http, &a.token, oid).await?;
    Ok(Grant { token: a.token, scopes: a.scopes })
}

/// `GET /me/drive`: a business drive of the same person.
async fn drive(http: &Http, access: &str, oid: &str) -> FR<()> {
    let Ok(r) = send(http, "GET", ME_DRIVE, vec![("Authorization", format!("Bearer {access}"))], vec![], 15_000).await else {
        return Err(FileFail::new(Reason::Policy, "drive gave no answer"));
    };
    let detail = format!("HTTP {}", r.status);
    match r.status {
        400 | 404 => return Err(FileFail::new(Reason::NoDrive, detail)),
        s if !(200..300).contains(&s) => return Err(FileFail::new(Reason::Policy, detail)),
        _ => {}
    }
    let d = json_or_empty(&r);
    if d.get("id").and_then(Value::as_str).unwrap_or("").is_empty() {
        return Err(FileFail::new(Reason::NoDrive, "no drive id"));
    }
    if d.get("driveType").and_then(Value::as_str) != Some("business") {
        return Err(FileFail::new(Reason::Binding, "driveType"));
    }
    let owner = d.pointer("/owner/user/id").and_then(Value::as_str).filter(|o| !o.is_empty());
    if owner.is_some_and(|o| !o.eq_ignore_ascii_case(oid)) {
        return Err(FileFail::new(Reason::Binding, "drive owner"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testing::{Net, run};
    use serde_json::json;
    use std::cell::Cell;

    /// A provider that answers as the test says and counts its calls.
    struct Fake {
        answer: FR<Authorized>,
        calls: Cell<u32>,
    }

    impl Fake {
        fn of(a: Authorized) -> Fake {
            Fake { answer: Ok(a), calls: Cell::new(0) }
        }
    }

    impl Delegated for Fake {
        async fn authorized(&self) -> FR<Authorized> {
            self.calls.set(self.calls.get() + 1);
            self.answer.clone()
        }
    }

    fn good() -> Authorized {
        Authorized {
            tenant: "tenant-1".into(),
            client: "client-1".into(),
            oid: "oid-1".into(),
            scopes: vec!["Files.ReadWrite".into(), "User.Read".into()],
            token: "opaque-token-1".into(),
        }
    }

    fn drive_of(owner: &str) -> Value {
        json!({ "id": "d1", "driveType": "business", "owner": { "user": { "id": owner } } })
    }

    /// The drive answers as given; any other request fails.
    fn net_for(drive: (u16, Value)) -> Net {
        let net = Net::new();
        net.answer(move |r| if r.url.starts_with("https://graph.microsoft.com/v1.0/me/drive") { (drive.0, drive.1.to_string()) } else { (500, "{}".into()) });
        net
    }

    const WHO: Account<'static> = Account { tenant: "tenant-1", client: "client-1", oid: Some("oid-1") };

    fn checked(provider: &impl Delegated, net: &Net, sign_in: LightSignIn, who: &Account) -> FR<Grant> {
        run(check(provider, &net.http(), &sign_in, who))
    }

    #[test]
    fn an_authorization_of_the_account_with_the_scope_and_a_business_drive_passes() {
        let net = net_for((200, drive_of("OID-1")));
        let grant = checked(&Fake::of(good()), &net, LightSignIn::default(), &WHO).expect("grant");
        assert_eq!((grant.scopes, grant.token.as_str()), (vec!["Files.ReadWrite".to_string(), "User.Read".to_string()], "opaque-token-1"));
        let seen = net.requests();
        assert_eq!((seen.len(), seen[0].method.as_str()), (1, "GET"));
        assert_eq!(seen[0].header("Authorization"), Some("Bearer opaque-token-1"));
        assert!(!seen[0].url.contains("opaque-token-1"));
    }

    #[test]
    fn an_authorization_of_another_tenant_user_or_client_is_a_binding_refusal() {
        for (field, name) in [("tenant", "tenant"), ("oid", "oid"), ("client", "client")] {
            let mut a = good();
            match field {
                "tenant" => a.tenant = "tenant-2".into(),
                "oid" => a.oid = "oid-2".into(),
                _ => a.client = "client-2".into(),
            }
            let net = net_for((200, drive_of("oid-1")));
            let e = checked(&Fake::of(a), &net, LightSignIn::default(), &WHO).unwrap_err();
            assert_eq!((e.reason, e.detail.as_str()), (Reason::Binding, name));
            assert!(net.requests().is_empty(), "{field}");
        }
        for who in [Account { oid: None, ..WHO }, Account { oid: Some(""), ..WHO }, Account { tenant: "", ..WHO }, Account { client: "", ..WHO }] {
            let net = net_for((200, drive_of("oid-1")));
            let provider = Fake::of(good());
            assert_eq!(checked(&provider, &net, LightSignIn::default(), &who).unwrap_err().reason, Reason::Binding);
            assert_eq!(provider.calls.get(), 0);
            assert!(net.requests().is_empty());
        }
    }

    #[test]
    fn the_access_token_is_opaque_and_never_read() {
        let lookalike = format!("x.{}.x", crate::js::base64_url(json!({ "tid": "tenant-2", "oid": "oid-2", "scp": "User.Read" }).to_string().as_bytes()));
        let net = net_for((200, drive_of("oid-1")));
        let grant = checked(&Fake::of(Authorized { token: lookalike.clone(), ..good() }), &net, LightSignIn::default(), &WHO).expect("grant");
        assert_eq!(grant.token, lookalike);
    }

    #[test]
    fn an_authorization_without_files_readwrite_or_a_token_is_no_grant() {
        for a in [
            Authorized { scopes: vec!["User.Read".into(), "Files.Read".into(), "Files.ReadWrite.AppFolder".into()], ..good() },
            Authorized { scopes: vec![], ..good() },
            Authorized { token: String::new(), ..good() },
        ] {
            let net = net_for((200, drive_of("oid-1")));
            let e = checked(&Fake::of(a), &net, LightSignIn::default(), &WHO).unwrap_err();
            assert_eq!((e.reason, e.detail.as_str()), (Reason::NoGrant, "scope"));
            assert!(net.requests().is_empty());
        }
    }

    #[test]
    fn files_readwrite_all_is_accepted() {
        let net = net_for((200, drive_of("oid-1")));
        let a = Authorized { scopes: vec!["Files.ReadWrite.All".into()], ..good() };
        assert_eq!(checked(&Fake::of(a), &net, LightSignIn::default(), &WHO).expect("grant").scopes, ["Files.ReadWrite.All"]);
    }

    #[test]
    fn mcas_and_broker_sign_ins_refuse_without_any_request() {
        for (sign_in, reason) in [
            (LightSignIn { mcas: Some(true), ..Default::default() }, Reason::Mcas),
            (LightSignIn { broker: Some(true), ..Default::default() }, Reason::SharedAccount),
        ] {
            let net = net_for((200, drive_of("oid-1")));
            let provider = Fake::of(good());
            assert_eq!(checked(&provider, &net, sign_in, &WHO).unwrap_err().reason, reason);
            assert_eq!(provider.calls.get(), 0);
            assert!(net.requests().is_empty());
        }
    }

    #[test]
    fn the_drive_probe_maps_403_to_policy_404_and_400_to_no_drive_and_a_personal_drive_to_binding() {
        let personal = json!({ "id": "d1", "driveType": "personal", "owner": { "user": { "id": "oid-1" } } });
        let cases = [
            ((403, json!({})), Reason::Policy, "HTTP 403"),
            ((401, json!({})), Reason::Policy, "HTTP 401"),
            ((500, json!({})), Reason::Policy, "HTTP 500"),
            ((404, json!({})), Reason::NoDrive, "HTTP 404"),
            ((400, json!({})), Reason::NoDrive, "HTTP 400"),
            ((200, json!({ "driveType": "business" })), Reason::NoDrive, "no drive id"),
            ((200, personal), Reason::Binding, "driveType"),
            ((200, drive_of("oid-2")), Reason::Binding, "drive owner"),
        ];
        for (drive, reason, detail) in cases {
            let net = net_for(drive);
            let e = checked(&Fake::of(good()), &net, LightSignIn::default(), &WHO).unwrap_err();
            assert_eq!((e.reason, e.detail.as_str()), (reason, detail));
        }
    }

    #[test]
    fn a_refusal_of_the_provider_is_passed_on_unchanged() {
        let provider = Fake { answer: Err(FileFail::new(Reason::Policy, "AADSTS53003")), calls: Cell::new(0) };
        let net = net_for((200, drive_of("oid-1")));
        assert_eq!(checked(&provider, &net, LightSignIn::default(), &WHO).unwrap_err(), FileFail::new(Reason::Policy, "AADSTS53003"));
        assert!(net.requests().is_empty());
    }
}
