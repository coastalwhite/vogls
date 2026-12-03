"""Type stubs for the native `vogls.vogls` extension module."""

from typing import Any, ClassVar, final

@final
class Bits:
    """A bit vector, possibly with `x` and `z` bits."""

    # Defining `__eq__` without `__hash__` makes the class unhashable.
    __hash__: ClassVar[None]  # type: ignore[assignment]

    @staticmethod
    def from_binary(size: int, value: str) -> Bits:
        """Parse `value` as `size` binary digits; raises `ValueError` if invalid."""

    @staticmethod
    def from_hex(size: int, value: str) -> Bits:
        """Parse `value` as a `size`-bit hexadecimal number; raises `ValueError` if invalid."""

    @staticmethod
    def from_octal(size: int, value: str) -> Bits:
        """Parse `value` as a `size`-bit octal number; raises `ValueError` if invalid."""

    @staticmethod
    def random(size: int, two_value_logic: bool = False) -> Bits:
        """`size` random bits; with `two_value_logic=False` they may include `x` and `z`."""

    @staticmethod
    def random_from_seed(size: int, seed: int, two_value_logic: bool = True) -> Bits:
        """`size` random bits from a generator seeded with `seed`."""

    @property
    def has_unknown(self) -> bool:
        """Whether any of the bits is `x` or `z`."""

    @property
    def size(self) -> int:
        """The width in bits."""

    def to_binary(self) -> str:
        """The bits as binary digits, most significant first, without prefix."""

    def to_hex(self) -> str:
        """The bits as uppercase hexadecimal digits, with `_` separators, without prefix."""

    def slice(self, offset: int, size: int) -> Bits:
        """The `size` bits starting at bit `offset`."""

    def __int__(self) -> int:
        """The unsigned value; raises `ValueError` if any bit is `x` or `z`."""

    def __eq__(self, other: object) -> bool: ...
    def __repr__(self) -> str: ...

# The rest of the native module is not typed yet.
def __getattr__(name: str) -> Any: ...
