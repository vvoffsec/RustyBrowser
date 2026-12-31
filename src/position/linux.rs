//! GeoClue, which has a list of the programs that may ask it.
//! <https://www.freedesktop.org/software/geoclue/docs/>

use std::sync::mpsc::channel;
use std::thread;

use futures_util::StreamExt;
use zbus::{Connection, OwnedObjectPath, Proxy, Result};

use super::{GeolocationError, GeolocationPositionData, LONGEST};
use crate::default_browser;

const NAME: &str = "org.freedesktop.GeoClue2";
const CITY: u32 = 4;
const EXACT: u32 = 8;
/// GeoClue has a huge negative number if it doesn't know the altitude.
const LOWEST: f64 = -500.0;

pub fn find(is_exact: bool) -> std::result::Result<GeolocationPositionData, GeolocationError> {
    let unavailable = |reason: &str| GeolocationError::position_unavailable(reason);
    let bus = zbus::block_on(Connection::system());
    let bus = bus.map_err(|_| unavailable("This system has no service for it"))?;
    let (sender, answer) = channel();
    let asked = bus.clone();
    thread::spawn(move || {
        let _ = sender.send(zbus::block_on(ask(&asked, is_exact)));
    });
    let answer = answer.recv_timeout(LONGEST);
    // GeoClue stops looking then, and so does the thread.
    let _ = zbus::block_on(bus.close());
    match answer {
        Ok(Ok(position)) => Ok(position),
        Ok(Err(zbus::Error::MethodError(name, ..))) if name.ends_with(".AccessDenied") => Err(
            GeolocationError::permission_denied("The system doesn't allow it"),
        ),
        _ => Err(unavailable("The system doesn't know it")),
    }
}

async fn ask(bus: &Connection, is_exact: bool) -> Result<GeolocationPositionData> {
    let manager = Proxy::new(
        bus,
        NAME,
        "/org/freedesktop/GeoClue2/Manager",
        "org.freedesktop.GeoClue2.Manager",
    )
    .await?;
    let client: OwnedObjectPath = manager.call("GetClient", &()).await?;
    let client = Proxy::new(bus, NAME, client, "org.freedesktop.GeoClue2.Client").await?;
    let program = default_browser::FILE.trim_end_matches(".desktop");
    client.set_property("DesktopId", program).await?;
    let accuracy = if is_exact { EXACT } else { CITY };
    client
        .set_property("RequestedAccuracyLevel", accuracy)
        .await?;
    let mut news = client.receive_signal("LocationUpdated").await?;
    client.call_method("Start", &()).await?;
    let new = news.next().await.ok_or(zbus::Error::InvalidReply)?;
    let (_, place): (OwnedObjectPath, OwnedObjectPath) = new.body().deserialize()?;
    let place = &Proxy::new(bus, NAME, place, "org.freedesktop.GeoClue2.Location").await?;
    let number = async |name| place.get_property::<f64>(name).await;
    // These are negative if GeoClue doesn't know them.
    let known = |number: f64| (number >= 0.0).then_some(number);
    let altitude = number("Altitude").await?;
    Ok(GeolocationPositionData {
        accuracy: number("Accuracy").await?,
        latitude: number("Latitude").await?,
        longitude: number("Longitude").await?,
        altitude: (altitude >= LOWEST).then_some(altitude),
        altitude_accuracy: None,
        heading: known(number("Heading").await?),
        speed: known(number("Speed").await?),
    })
}
