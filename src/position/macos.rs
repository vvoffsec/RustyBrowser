use super::{GeolocationError, GeolocationPositionData};

pub fn find(_: bool) -> Result<GeolocationPositionData, GeolocationError> {
    Err(GeolocationError::position_unavailable(
        "Not on this system yet",
    ))
}
