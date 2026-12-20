#[macro_export]
macro_rules! bitflags {
    (
        $(#[$structmeta:meta])*
        $vis:vis struct $name:ident: $ctype:ty {
            $(
            $(#[$itemmeta:meta])*
            $itemvis:vis const $itemname:ident = $itemexpr:expr;
            )*

            $(
            :

            $(fn $utilname:ident)*
            $(op $opname:ident)*
            )?
        }
    ) => {
        $(#[$structmeta])*
        #[derive(Default, Clone, Copy)]
        #[repr(transparent)]
        $vis struct $name($ctype);

        impl $name {
            pub const EMPTY: Self = Self(0);
            pub const ALL: Self = Self(0$(| Self::$itemname.0)*);

            $(
            $(#[$itemmeta])*
            $itemvis const $itemname: Self = Self($itemexpr);
            )*

            $($($crate::bitflags! { @fn $utilname, $ctype })*)?
        }

        $($($crate::bitflags! { @op $opname, $name, $ctype })*)?

    };
    (@fn contains, $ctype:ty) => {
        pub fn contains(self, other: Self) -> bool {
            self.0 & other.0 == other.0
        }
    };
    (@op or, $name:ident, $ctype:ty) => {
        impl ::std::ops::BitOr<Self> for $name {
            type Output = Self;
            #[inline(always)]
            fn bitor(self, other: Self) -> Self::Output {
                Self(self.0 | other.0)
            }
        }
        impl ::std::ops::BitOrAssign<Self> for $name {
            #[inline(always)]
            fn bitor_assign(&mut self, other: Self) {
                self.0 |= other.0;
            }
        }
    };
}
