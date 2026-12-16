use serde::de::{self, Deserializer, Visitor};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::marker::PhantomData;

/// A numeric limit that is either left to the active profile, explicitly unlimited, or a value.
///
/// It is written as a number, the string `"unlimited"`, or `null` for unset. A stored number
/// equal to the type's maximum, which older snapshots used for "no limit", reads as unlimited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Limit<T> {
    /// Not set: the runtime fills it in from the active profile when the agent is registered.
    #[default]
    Unset,
    /// Explicitly no limit.
    Unlimited,
    /// At most this value.
    At(T),
}

/// The numeric types a [`Limit`] can hold.
pub trait LimitValue: Copy + Ord + fmt::Display {
    /// The largest value, which older snapshots stored to mean unlimited.
    const MAX: Self;
    /// Converts a JSON integer, if it fits.
    fn from_u64(value: u64) -> Option<Self>;
    /// Converts to a JSON integer.
    fn to_u64(self) -> u64;
}

macro_rules! limit_value {
    ($($t:ty),*) => {$(
        impl LimitValue for $t {
            const MAX: Self = <$t>::MAX;
            fn from_u64(value: u64) -> Option<Self> {
                <$t>::try_from(value).ok()
            }
            fn to_u64(self) -> u64 {
                u64::from(self)
            }
        }
    )*};
}

limit_value!(u8, u32, u64);

impl<T: LimitValue> Limit<T> {
    /// Returns whether the limit is unset.
    pub fn is_unset(&self) -> bool {
        matches!(self, Self::Unset)
    }

    /// Returns the value, or `None` when there is no limit. Unset counts as no limit.
    pub fn value(&self) -> Option<T> {
        match self {
            Self::At(v) => Some(*v),
            Self::Unset | Self::Unlimited => None,
        }
    }

    /// Returns this limit when it is set, otherwise `fallback`.
    pub fn or(self, fallback: Self) -> Self {
        if self.is_unset() { fallback } else { self }
    }

    /// Returns the tighter of two limits; unset and unlimited both lose to a value.
    pub fn tighter(self, other: Self) -> Self {
        match (self.value(), other.value()) {
            (Some(a), Some(b)) => Self::At(a.min(b)),
            (Some(a), None) => Self::At(a),
            (None, Some(b)) => Self::At(b),
            (None, None) => {
                if self.is_unset() && other.is_unset() {
                    Self::Unset
                } else {
                    Self::Unlimited
                }
            }
        }
    }

    /// Returns the value, or `T::MAX` when there is no limit.
    pub fn value_or_max(&self) -> T {
        self.value().unwrap_or(T::MAX)
    }
}

impl<T> From<T> for Limit<T> {
    fn from(value: T) -> Self {
        Self::At(value)
    }
}

impl<T: LimitValue> fmt::Display for Limit<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unset => f.write_str("unset"),
            Self::Unlimited => f.write_str("unlimited"),
            Self::At(v) => write!(f, "{v}"),
        }
    }
}

impl<T: LimitValue> Serialize for Limit<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unset => serializer.serialize_none(),
            Self::Unlimited => serializer.serialize_str("unlimited"),
            Self::At(v) => serializer.serialize_u64(v.to_u64()),
        }
    }
}

impl<'de, T: LimitValue> Deserialize<'de> for Limit<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LimitVisitor<T>(PhantomData<T>);

        impl<'de, T: LimitValue> Visitor<'de> for LimitVisitor<T> {
            type Value = Limit<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a non-negative integer, \"unlimited\" or null")
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Limit::Unset)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Limit::Unset)
            }

            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                d.deserialize_any(self)
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                let value = T::from_u64(v)
                    .ok_or_else(|| E::custom(format!("limit {v} is out of range")))?;
                if value == T::MAX {
                    Ok(Limit::Unlimited)
                } else {
                    Ok(Limit::At(value))
                }
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                let v = u64::try_from(v)
                    .map_err(|_| E::custom(format!("limit {v} must not be negative")))?;
                self.visit_u64(v)
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v == "unlimited" {
                    Ok(Limit::Unlimited)
                } else {
                    Err(E::custom(format!(
                        "expected a number or \"unlimited\", got \"{v}\""
                    )))
                }
            }
        }

        deserializer.deserialize_option(LimitVisitor(PhantomData))
    }
}

#[cfg(test)]
mod tests {
    use super::Limit;

    #[test]
    fn limits_round_trip_and_read_legacy_maximum_as_unlimited() {
        for (json, limit) in [
            ("null", Limit::<u32>::Unset),
            ("\"unlimited\"", Limit::Unlimited),
            ("7", Limit::At(7)),
        ] {
            let parsed: Limit<u32> = serde_json::from_str(json).unwrap();
            assert_eq!(parsed, limit);
            assert_eq!(serde_json::to_string(&limit).unwrap(), json);
        }
        let legacy: Limit<u32> = serde_json::from_str("4294967295").unwrap();
        assert_eq!(legacy, Limit::Unlimited);
        assert!(serde_json::from_str::<Limit<u32>>("-1").is_err());
        assert!(serde_json::from_str::<Limit<u32>>("\"none\"").is_err());
        assert_eq!(Limit::At(3u32).tighter(Limit::Unlimited), Limit::At(3));
        assert_eq!(Limit::<u32>::Unset.or(Limit::At(5)), Limit::At(5));
    }
}
