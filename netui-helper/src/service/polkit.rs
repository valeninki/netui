//! Asks polkit whether a caller may change profiles.

use std::{collections::HashMap, time::Duration};

use zbus::{
    Connection,
    message::{Flags, Header},
    names::UniqueName,
    proxy,
    zvariant::Value,
};

use super::{Error, systemd::within};

const POLKIT: &str = "polkit";

/// Named in the helper's polkit policy, which says who may do this.
pub const ACTION: &str = "dev.valentinus.netui1.change-profile";

/// Lets polkit ask a person.
const ALLOW_USER_INTERACTION: u32 = 1;

type Subject<'a> = (&'a str, HashMap<&'a str, Value<'a>>);

/// Whether the caller is authorized, whether it could be after asking a person, and details.
type Answer = (bool, bool, HashMap<String, String>);

#[proxy(
    interface = "org.freedesktop.PolicyKit1.Authority",
    default_service = "org.freedesktop.PolicyKit1",
    default_path = "/org/freedesktop/PolicyKit1/Authority"
)]
trait Authority {
    fn check_authorization(
        &self,
        subject: &Subject<'_>,
        action: &str,
        details: &HashMap<&str, &str>,
        flags: u32,
        cancellation_id: &str,
    ) -> zbus::Result<Answer>;
    fn cancel_check_authorization(&self, cancellation_id: &str) -> zbus::Result<()>;
}

pub struct Polkit {
    authority: AuthorityProxy<'static>,
    /// For an answer that needs a person.
    patience: Duration,
}

impl Polkit {
    pub async fn new(bus: &Connection, patience: Duration) -> zbus::Result<Self> {
        Ok(Self {
            authority: AuthorityProxy::new(bus).await?,
            patience,
        })
    }

    /// Fails unless polkit says that `caller` may do what it asks for in `call`.
    pub async fn authorize(&self, caller: &UniqueName<'_>, call: &Header<'_>) -> Result<(), Error> {
        let call = call.primary();
        // The bus never gives the same name to another connection.
        let subject = (
            "system-bus-name",
            HashMap::from([("name", caller.as_str().into())]),
        );
        let flags = if call.flags().contains(Flags::AllowInteractiveAuth) {
            ALLOW_USER_INTERACTION
        } else {
            0
        };
        let id = format!("{caller} {}", call.serial_num());
        let details = HashMap::new();
        let check = self
            .authority
            .check_authorization(&subject, ACTION, &details, flags, &id);

        match within(POLKIT, self.patience, check).await {
            Ok((true, ..)) => Ok(()),
            Ok((false, true, _)) => Err(Error::AuthorizationRequired),
            Ok((false, false, _)) => Err(Error::NotAuthorized("polkit does not allow it".into())),
            Err(error) => {
                if matches!(error, Error::NoAnswer(_)) {
                    // Otherwise the question stays on the screen, with nobody to answer to.
                    let _ = self.authority.cancel_check_authorization(&id).await;
                }
                Err(Error::NotAuthorized(error.to_string()))
            }
        }
    }
}
