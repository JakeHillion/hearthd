//! Where the sun is in the sky.

use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::matter::SunPositionCluster;

const SECONDS_PER_DAY: f64 = 86_400.0;

/// The Julian day the Unix epoch fell on.
const UNIX_EPOCH_JULIAN_DAY: f64 = 2_440_587.5;

/// The Julian day of the J2000.0 epoch.
const J2000_JULIAN_DAY: f64 = 2_451_545.0;

const DAYS_PER_CENTURY: f64 = 36_525.0;

/// The sun's position seen from a latitude and longitude at `when`, by NOAA's solar
/// calculator equations. It is the geometric position, without refraction.
pub fn position(latitude: f64, longitude: f64, when: SystemTime) -> SunPositionCluster {
    let seconds = when
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let julian_day = seconds / SECONDS_PER_DAY + UNIX_EPOCH_JULIAN_DAY;
    let t = (julian_day - J2000_JULIAN_DAY) / DAYS_PER_CENTURY;

    let mean_longitude = (280.46646 + t * (36000.76983 + t * 0.0003032))
        .rem_euclid(360.0)
        .to_radians();
    let mean_anomaly = (357.52911 + t * (35999.05029 - 0.0001537 * t)).to_radians();
    let eccentricity = 0.016708634 - t * (0.000042037 + 0.0000001267 * t);
    let centre = mean_anomaly.sin() * (1.914602 - t * (0.004817 + 0.000014 * t))
        + (2.0 * mean_anomaly).sin() * (0.019993 - 0.000101 * t)
        + (3.0 * mean_anomaly).sin() * 0.000289;
    let omega = (125.04 - 1_934.136 * t).to_radians();
    let apparent_longitude =
        (mean_longitude.to_degrees() + centre - 0.00569 - 0.00478 * omega.sin()).to_radians();
    let obliquity = (23.0
        + (26.0 + (21.448 - t * (46.815 + t * (0.00059 - t * 0.001813))) / 60.0) / 60.0
        + 0.00256 * omega.cos())
    .to_radians();
    let declination = (obliquity.sin() * apparent_longitude.sin()).asin();

    let y = (obliquity / 2.0).tan().powi(2);
    let equation_of_time_minutes = 4.0
        * (y * (2.0 * mean_longitude).sin() - 2.0 * eccentricity * mean_anomaly.sin()
            + 4.0 * eccentricity * y * mean_anomaly.sin() * (2.0 * mean_longitude).cos()
            - 0.5 * y * y * (4.0 * mean_longitude).sin()
            - 1.25 * eccentricity * eccentricity * (2.0 * mean_anomaly).sin())
        .to_degrees();

    let clock_minutes = seconds.rem_euclid(SECONDS_PER_DAY) / 60.0;
    let solar_minutes =
        (clock_minutes + equation_of_time_minutes + 4.0 * longitude).rem_euclid(1_440.0);
    let hour_angle = (solar_minutes / 4.0 - 180.0).to_radians();

    let latitude = latitude.to_radians();
    let zenith = (latitude.sin() * declination.sin()
        + latitude.cos() * declination.cos() * hour_angle.cos())
    .clamp(-1.0, 1.0)
    .acos();
    let from_south = ((latitude.sin() * zenith.cos() - declination.sin())
        / (latitude.cos() * zenith.sin()))
    .clamp(-1.0, 1.0)
    .acos()
    .to_degrees();
    let azimuth = if hour_angle > 0.0 {
        180.0 + from_south
    } else {
        180.0 - from_south
    };

    SunPositionCluster {
        elevation: ((90.0 - zenith.to_degrees()) * 10.0).round() as i16,
        azimuth: ((azimuth * 10.0).round() as u16) % 3_600,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// Against another implementation of the same equations.
    #[test]
    fn the_sun_is_where_it_should_be() {
        for (latitude, longitude, seconds, elevation, azimuth) in [
            (59.9139, 10.7522, 1_782_043_200, 528, 1_957),
            (59.9139, 10.7522, 1_797_865_200, -51, 2_300),
            (59.9139, 10.7522, 1_797_897_600, -527, 171),
            (-33.8688, 151.2093, 1_772_330_400, 637, 42),
            (0.0, 0.0, 1_774_000_000, 548, 901),
        ] {
            let when = UNIX_EPOCH + Duration::from_secs(seconds);
            assert_eq!(
                position(latitude, longitude, when),
                SunPositionCluster { elevation, azimuth }
            );
        }
    }
}
