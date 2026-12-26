//! Asks polkit whether a caller may change profiles.

use std::collections::HashMap;

use zbus::{
    Connection,
    fdo::{self, DBusProxy},
    message::{Flags, Header},
    names::UniqueName,
    proxy,
    zvariant::Value,
};

use super::{Error, Limits, questions::Questions, systemd::within};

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
    bus: DBusProxy<'static>,
    authority: AuthorityProxy<'static>,
    questions: Questions,
    limits: Limits,
}

impl Polkit {
    /// Nothing else should use `bus`. A bus can limit the number of unanswered calls of a
    /// connection, and those to polkit can take long.
    pub async fn new(bus: &Connection, limits: Limits) -> zbus::Result<Self> {
        Ok(Self {
            bus: DBusProxy::new(bus).await?,
            authority: AuthorityProxy::new(bus).await?,
            questions: Questions::default(),
            limits,
        })
    }

    /// Fails unless polkit says that `caller` may do what it asks for in `call`.
    ///
    /// With `can_be_canceled`, [`cancel`](Self::cancel) makes this fail. It also fails once
    /// `stopping` is ready.
    pub async fn authorize(
        &self,
        caller: &UniqueName<'_>,
        call: &Header<'_>,
        can_be_canceled: bool,
        stopping: impl Future<Output = ()>,
    ) -> Result<(), Error> {
        let mut question = self.questions.open(caller, can_be_canceled)?;
        let user = self.bus.get_connection_unix_user(caller.as_ref().into());
        let user = user.await.map_err(|error| match error {
            fdo::Error::NameHasNoOwner(_) => Error::CallerLeft,
            error => error.into(),
        })?;
        question.count_for(user)?;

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

        let answer = tokio::select! {
            // If both are ready, the caller no longer wants it.
            biased;
            Ok(ended) = &mut question.canceled => {
                self.withdraw(&id).await;
                // In this order: whoever canceled it may ask the next question at once.
                drop(question);
                drop(ended);
                return Err(Error::Canceled);
            }
            () = stopping => {
                self.withdraw(&id).await;
                return Err(Error::Stopping);
            }
            answer = within(POLKIT, self.limits.authorize, check) => answer,
        };
        match answer {
            Ok((true, ..)) => Ok(()),
            Ok((false, true, _)) => Err(Error::AuthorizationRequired),
            Ok((false, false, _)) => Err(Error::NotAuthorized("polkit does not allow it".into())),
            Err(error) => {
                if matches!(error, Error::NoAnswer(_)) {
                    self.withdraw(&id).await;
                }
                Err(Error::NotAuthorized(error.to_string()))
            }
        }
    }

    /// Makes an [`authorize`](Self::authorize) for `caller` that is still waiting fail, and
    /// returns after that. Returns false if there is none that can be canceled.
    pub async fn cancel(&self, caller: &UniqueName<'_>) -> bool {
        self.questions.cancel(caller).await
    }

    /// Otherwise the question stays on the screen, with nobody to answer to.
    async fn withdraw(&self, id: &str) {
        let cancel = self.authority.cancel_check_authorization(id);
        // A polkit that does not answer the question may not answer this either.
        let _ = within(POLKIT, self.limits.answer, cancel).await;
    }
}
