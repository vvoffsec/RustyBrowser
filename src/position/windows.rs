//! <https://learn.microsoft.com/uwp/api/windows.devices.geolocation.geolocator>

use windows::Devices::Geolocation::{Geolocator, PositionAccuracy};
use windows::Foundation::{IReference, TimeSpan};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::core::Result;

use super::{GeolocationError, GeolocationPositionData, LONGEST};

/// Windows counts in steps of 100 nanoseconds.
const SECOND: i64 = 10_000_000;

pub fn find(is_exact: bool) -> std::result::Result<GeolocationPositionData, GeolocationError> {
    ask(is_exact).map_err(|error| {
        // The person has switched it off in the settings of Windows.
        if error.code() == E_ACCESSDENIED {
            GeolocationError::permission_denied("Windows doesn't allow it")
        } else {
            GeolocationError::position_unavailable("Windows doesn't know it")
        }
    })
}

fn ask(is_exact: bool) -> Result<GeolocationPositionData> {
    let system = Geolocator::new()?;
    system.SetDesiredAccuracy(if is_exact {
        PositionAccuracy::High
    } else {
        PositionAccuracy::Default
    })?;
    let age = TimeSpan {
        Duration: 5 * SECOND,
    };
    let longest = TimeSpan {
        Duration: LONGEST.as_secs() as i64 * SECOND,
    };
    let found = system.GetGeopositionAsyncWithAgeAndTimeout(age, longest)?;
    let found = found.join()?.Coordinate()?;
    let place = found.Point()?.Position()?;
    let altitude_accuracy = number(found.AltitudeAccuracy());
    Ok(GeolocationPositionData {
        accuracy: found.Accuracy()?,
        latitude: place.Latitude,
        longitude: place.Longitude,
        // It's 0 if Windows doesn't know it.
        altitude: altitude_accuracy.map(|_| place.Altitude),
        altitude_accuracy,
        heading: number(found.Heading()),
        speed: number(found.Speed()),
    })
}

fn number(value: Result<IReference<f64>>) -> Option<f64> {
    let value = value.and_then(|value| value.Value()).ok();
    value.filter(|value| value.is_finite() && *value >= 0.0)
}
