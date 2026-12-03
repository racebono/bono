//! Rain as steps between the plugin's levels, at rates set by the forecast stretch in force.

use super::LEVELS;

/// The nearest of the plugin's rain [`LEVELS`], as an index
pub fn level_of(rain: f64) -> u8 {
    let mut nearest = 0;
    for (i, level) in LEVELS.iter().enumerate() {
        if (rain - level).abs() < (rain - LEVELS[nearest]).abs() {
            nearest = i;
        }
    }
    nearest as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_of_is_the_nearest_level() {
        assert_eq!(level_of(0.0), 0);
        assert_eq!(level_of(0.05), 1);
        assert_eq!(level_of(0.149), 2);
        assert_eq!(level_of(1.0), 5);
        assert_eq!(level_of(1.4), 5);
        assert_eq!(level_of(-0.1), 0);
        assert_eq!(level_of(f64::NAN), 0);
    }
}
