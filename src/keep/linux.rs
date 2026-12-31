//! The key is in the keyring of the desktop, such as that of GNOME or KDE, which the person's
//! password opens when they sign in.

use std::collections::HashMap;
use std::path::Path;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use zbus::{Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Proxy, Variant};
use zeroize::Zeroizing;

use super::{Key, new_key};

const SECRETS: &str = "org.freedesktop.secrets";
const NAME: &str = "RustyBrowser history and bookmarks";

/// A secret on its way: the connection it's for, nothing, the secret itself and its type.
#[derive(Deserialize, Serialize, zbus::zvariant::Type)]
struct Secret(OwnedObjectPath, Vec<u8>, Vec<u8>, String);

pub fn key(_: &Path) -> Result<Key, String> {
    zbus::block_on(ask()).map_err(|error| format!("this desktop has no keyring for it ({error})"))
}

async fn ask() -> zbus::Result<Key> {
    let bus = Connection::session().await?;
    let path = "/org/freedesktop/secrets";
    let service = Proxy::new(&bus, SECRETS, path, "org.freedesktop.Secret.Service").await?;
    // Other programs of the person can ask for the key anyway, so nothing hides it on its way.
    let (_, session): (OwnedVariant, OwnedObjectPath) = service
        .call("OpenSession", &("plain", Variant::from("")))
        .await?;
    let kind = HashMap::from([("application", "rustybrowser"), ("use", "places")]);
    let (mut found, locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) =
        service.call("SearchItems", &(&kind,)).await?;
    if found.is_empty() && !locked.is_empty() {
        unlock(&bus, &service, &locked).await?;
        found = locked;
    }
    if let Some(item) = found.first() {
        let item = Proxy::new(&bus, SECRETS, item, "org.freedesktop.Secret.Item").await?;
        let secret: Secret = item.call("GetSecret", &(&session,)).await?;
        let secret = Zeroizing::new(secret.2);
        let key = secret.as_slice().try_into().map(Zeroizing::new);
        return key.map_err(|_| zbus::Error::Failure("the key is damaged".into()));
    }

    let place: OwnedObjectPath = service.call("ReadAlias", &("default",)).await?;
    if place.as_str() == "/" {
        return Err(zbus::Error::Failure("it has no place for new keys".into()));
    }
    unlock(&bus, &service, std::slice::from_ref(&place)).await?;
    let place = Proxy::new(&bus, SECRETS, place, "org.freedesktop.Secret.Collection").await?;
    let key = new_key().map_err(zbus::Error::Failure)?;
    let about = HashMap::from([
        ("org.freedesktop.Secret.Item.Label", Variant::from(NAME)),
        (
            "org.freedesktop.Secret.Item.Attributes",
            Variant::from(kind),
        ),
    ]);
    let secret = Secret(
        session,
        Vec::new(),
        key.to_vec(),
        "application/octet-stream".into(),
    );
    let (_, question): (OwnedObjectPath, OwnedObjectPath) =
        place.call("CreateItem", &(about, secret, true)).await?;
    answer(&bus, &question).await?;
    Ok(key)
}

/// It's mostly open already. If not, the desktop asks the person for its password.
async fn unlock(
    bus: &Connection,
    service: &Proxy<'_>,
    what: &[OwnedObjectPath],
) -> zbus::Result<()> {
    let (_, question): (Vec<OwnedObjectPath>, OwnedObjectPath) =
        service.call("Unlock", &(what,)).await?;
    answer(bus, &question).await
}

/// Lets the desktop ask what it wants to, and waits for the person.
async fn answer(bus: &Connection, question: &ObjectPath<'_>) -> zbus::Result<()> {
    if question.as_str() == "/" {
        return Ok(());
    }
    let prompt = Proxy::new(bus, SECRETS, question, "org.freedesktop.Secret.Prompt").await?;
    let mut answers = prompt.receive_signal("Completed").await?;
    let _: () = prompt.call("Prompt", &("",)).await?;
    let answer = answers.next().await;
    let is_dismissed = match answer {
        Some(answer) => answer.body().deserialize::<(bool, OwnedVariant)>()?.0,
        None => true,
    };
    if is_dismissed {
        return Err(zbus::Error::Failure("it stays locked".into()));
    }
    Ok(())
}
