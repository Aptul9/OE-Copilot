//! Who the account is, for a file send: the pair (tenant, object id) the light agent already holds in memory, the
//! tenant its last Teams redeem used and the object id `identify()` read. Nothing here reads a file, a credential or a
//! token.

use crate::agent::run::Light;

/// A GUID in any case as lower case; a braced, short or non-hex string is none.
pub fn guid(s: &str) -> Option<String> {
    let ok = s.len() == 36 && s.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() });
    ok.then(|| s.to_ascii_lowercase())
}

/// Another sign-in of the slot than the one `me` was read under: the generation of the sign-in row, written at each new
/// sign-in, changed. That is the only sign of another user of the same tenant, and nothing is read for it.
fn signed_in_again(l: &Light) -> bool {
    l.me_at.get().is_some_and(|at| at != l.sign_in().at)
}

/// The tenant and the object id of the account as lower case GUIDs; None while either is unknown: before `identify()`
/// and the first redeem, for a shared account (nothing latched), for a value that is no GUID, and when the sign-in is not
/// the one the object id was read under (its tenant or its generation changed, or no generation was recorded).
pub fn pair_of(l: &Light) -> Option<(String, String)> {
    // a pair without the generation it was identified under is unknown
    l.me_at.get()?;
    let oid = guid(&l.me.borrow().0)?;
    let tid = guid(&l.token.tenant_id()?)?;
    let read_under = l.me_tenant.borrow();
    if (!read_under.is_empty() && *read_under != tid) || signed_in_again(l) {
        return None;
    }
    Some((tid, oid))
}

/// Run after `identify()` and after each read that redeems a sign-in. When the tenant or the generation of the sign-in
/// changed since the account was identified, the access tokens are redeemed again from the stored sign-in and the account
/// is identified again at the next read: true then.
pub fn sync(l: &Light) -> bool {
    let tenant = l.token.tenant_id().and_then(|t| guid(&t));
    let read_under = l.me_tenant.borrow().clone();
    let stale = (!read_under.is_empty() && tenant.as_deref().is_some_and(|t| t != read_under)) || signed_in_again(l);
    if stale {
        l.me.borrow_mut().0.clear();
        l.me_tenant.borrow_mut().clear();
        l.me_at.set(None);
        // an access token of the earlier user may still be held: the next one is redeemed from the stored sign-in
        l.token.renew_all();
    }
    stale
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::calls::fake::spawner;
    use crate::agent::config::{Broker, Env, load};
    use crate::agent::run::{Notify, Parts};
    use crate::agent::store::Store;
    use crate::agent::testing::{Net, run, temp_dir};
    use crate::agent::token::{IC3, StoredToken, Token};
    use crate::state::{LightSignIn, key};
    use futures_util::future::LocalBoxFuture;
    use serde_json::json;
    use std::rc::Rc;

    const TID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
    const TID2: &str = "6f1c2a9e-0b4d-4e0a-9d7e-3a5b7c9d1e2f";
    const OID: &str = "11111111-2222-3333-4444-555555555555";
    const OID2: &str = "99999999-8888-7777-6666-555555555555";

    struct Quiet;

    impl Notify for Quiet {
        fn message<'a>(&'a self, _: &'a str, _: &'a str, _: &'a str) -> LocalBoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn alert<'a>(&'a self, _: &'a str, _: &'a str) -> LocalBoxFuture<'a, usize> {
            Box::pin(async { 0 })
        }
        fn notice<'a>(&'a self, _: &'a str, _: &'a str) -> LocalBoxFuture<'a, usize> {
            Box::pin(async { 0 })
        }
        fn call<'a>(&'a self, _: &'a str, _: &'a str, _: i64, _: i64, _: bool) -> LocalBoxFuture<'a, usize> {
            Box::pin(async { 0 })
        }
        fn device_count(&self) -> usize {
            0
        }
    }

    fn stored(tenant: &str) -> StoredToken {
        StoredToken { refresh_token: "rt".into(), client_id: "client".into(), tenant_id: tenant.into(), region: "emea".into(), expires_on: 4_000_000_000, capture_id: None }
    }

    /// A light agent of slot 7 whose token endpoint answers any redeem, signed in under `tenant`, no one identified yet.
    fn light(tenant: &str, shared: bool) -> (Rc<crate::agent::run::Light>, Net) {
        let dir = temp_dir();
        let mut env: Env = [("ACCOUNT", "7"), ("DOMAIN", "relay.example")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        env.insert("DB_PATH".into(), dir.join("messages.db").display().to_string());
        env.insert("APP_DB".into(), dir.join("app.db").display().to_string());
        let config = load(&env).expect("config");
        let store = Store::open(&config.db_path).expect("store");
        stored(tenant).save(&config.light_token_file).expect("token");
        let net = Net::new();
        net.answer(|_| (200, json!({ "access_token": "opaque", "refresh_token": "rt-2", "expires_in": 3600 }).to_string()));
        let broker = shared.then(|| Broker { url: "http://agent:8765".into(), key: "key".into(), account: "user".into(), region: "emea".into() });
        let (spawn, _) = spawner();
        let l = crate::agent::run::Light::new(Parts {
            token: Rc::new(Token::new(config.light_token_file.clone(), broker, net.http())),
            config,
            store,
            notifier: Rc::new(Quiet),
            http: net.http(),
            calls_wanted: Box::new(|| true),
            status: None,
            spawn,
        });
        (l, net)
    }

    /// The sign-in row of the slot, as the browser run writes it at each new sign-in: `at` is its generation.
    fn signed_in_at(l: &crate::agent::run::Light, at: f64) {
        let row = LightSignIn { at, expires_on: 4_000_000_000.0, ..Default::default() };
        l.store.set_state(key::LIGHT_TOKEN, &crate::js::stringify(&crate::agent::run::sign_json(&row)));
    }

    fn identified(l: &crate::agent::run::Light, oid: &str) {
        l.me_at.set(Some(l.sign_in().at));
        *l.me.borrow_mut() = (oid.into(), "Me Myself".into());
        *l.me_tenant.borrow_mut() = l.token.tenant_id().unwrap_or_default().to_ascii_lowercase();
    }

    fn redeem(l: &crate::agent::run::Light) {
        l.token.renew_all();
        run(async { l.token.access_token(IC3).await.expect("token") });
    }

    fn pair(tid: &str, oid: &str) -> (String, String) {
        (tid.into(), oid.into())
    }

    #[test]
    fn the_pair_is_the_latched_tenant_and_the_identified_oid_as_lower_case_guids() {
        let (l, net) = light(&TID.to_uppercase(), false);
        assert_eq!(pair_of(&l), None, "before identify() and before any redeem");
        identified(&l, &OID.to_uppercase());
        assert_eq!(pair_of(&l), None, "the oid alone is not a pair");
        redeem(&l);
        assert_eq!(pair_of(&l), Some(pair(TID, OID)));
        assert_eq!(net.requests().len(), 1, "no request of its own");
        std::fs::remove_file(&l.config.light_token_file).expect("removed");
        assert_eq!(pair_of(&l), Some(pair(TID, OID)), "no file is read");
        l.store.set_state(key::ME, &json!({ "name": "Someone Else", "email": "else@other.example", "tenant": "Other Srl", "av": "", "logo": "" }).to_string());
        assert_eq!(pair_of(&l), Some(pair(TID, OID)), "the display values are not consulted");
    }

    #[test]
    fn an_unknown_value_is_no_pair() {
        let (l, _) = light(TID, false);
        redeem(&l);
        for oid in ["", "not-a-guid", "{11111111-2222-3333-4444-555555555555}"] {
            identified(&l, oid);
            assert_eq!(pair_of(&l), None, "{oid}");
        }
        for tenant in ["", "tenant-1", "{0f8fad5b-d9cb-469f-a165-70867728950e}"] {
            let (l, _) = light(tenant, false);
            redeem(&l);
            identified(&l, OID);
            assert_eq!(pair_of(&l), None, "{tenant}");
        }
    }

    #[test]
    fn a_shared_account_has_no_pair() {
        let (l, net) = light(TID, true);
        net.answer(|_| (200, json!({ "token": "resource-token" }).to_string()));
        run(async { l.token.access_token(IC3).await.expect("token") });
        identified(&l, OID);
        assert_eq!(pair_of(&l), None);
    }

    #[test]
    fn a_tenant_that_changed_since_identify_is_no_pair() {
        let (l, _) = light(TID, false);
        redeem(&l);
        identified(&l, OID);
        assert_eq!(pair_of(&l), Some(pair(TID, OID)));
        stored(TID2).save(&l.config.light_token_file).expect("signed in again");
        redeem(&l);
        assert_eq!(l.token.tenant_id().as_deref(), Some(TID2));
        assert_eq!(pair_of(&l), None, "the new tenant is not paired with the oid of the previous sign-in");
    }

    #[test]
    fn a_guid_is_lower_cased_and_anything_else_is_refused() {
        assert_eq!(guid("0F8FAD5B-D9CB-469F-A165-70867728950E").as_deref(), Some(TID));
        assert_eq!(guid(TID).as_deref(), Some(TID));
        for bad in [
            "",
            "{0f8fad5b-d9cb-469f-a165-70867728950e}",
            "0f8fad5b-d9cb-469f-a165-7086772895",
            "0f8fad5bd9cb469fa16570867728950e",
            "0f8fad5b-d9cb-469f-a165-70867728950g",
            " 0f8fad5b-d9cb-469f-a165-70867728950e",
            "tenant-1",
            "0f8fad5b-d9cb-469f-a165-70867728950\u{e9}",
        ] {
            assert_eq!(guid(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_sign_in_to_another_tenant_has_the_account_identified_again() {
        let (l, _) = light(TID, false);
        redeem(&l);
        identified(&l, OID);
        assert!(!sync(&l));
        stored(TID2).save(&l.config.light_token_file).expect("signed in again");
        redeem(&l);
        assert!(sync(&l), "the account has to be identified again");
        assert_eq!(l.me.borrow().0, "", "the account is identified again at the next read");
        assert_eq!(*l.me_tenant.borrow(), "");
    }

    #[test]
    fn another_user_of_the_same_tenant_is_never_paired_with_the_old_oid() {
        let (l, _) = light(TID, false);
        signed_in_at(&l, 1000.0);
        redeem(&l);
        identified(&l, OID);
        assert!(!sync(&l));

        // another user signs in to the same slot, same tenant: only the generation of the sign-in changes
        signed_in_at(&l, 2000.0);
        assert_eq!(pair_of(&l), None, "a use is blocked at once");
        assert!(sync(&l), "the account has to be identified again");
        assert_eq!((l.me.borrow().0.as_str(), l.me_at.get()), ("", None));
        assert!(!sync(&l), "still unknown: nothing happens");
        assert_eq!(pair_of(&l), None);

        identified(&l, OID2);
        assert!(!sync(&l));
        assert_eq!(pair_of(&l), Some(pair(TID, OID2)));
    }
}
