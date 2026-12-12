use std::fmt;

use zeroize::ZeroizeOnDrop;

/// A zeroizing owner whose contents are omitted from debug output.
pub struct Secret<T: ZeroizeOnDrop>(pub(crate) T);

impl<T: ZeroizeOnDrop> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl<T: AsRef<[u8]> + ZeroizeOnDrop> AsRef<[u8]> for Secret<T> {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl<T: ZeroizeOnDrop> From<T> for Secret<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}
