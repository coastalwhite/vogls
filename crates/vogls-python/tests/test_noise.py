import math

import numpy as np
import pytest

import vogls as vg

# --------------------------------------------------------------------------- #
# A pure-Python ChaCha12 + Box-Muller reference
#
# The point of `noise()` is an SNR curve that can be regenerated, so the whole
# seed-to-sample mapping is part of the contract rather than an implementation
# detail. This reference is what gives the pinned values below their authority:
# they agree with an implementation written from the algorithm, not just with
# whatever the kernel happened to emit.
# --------------------------------------------------------------------------- #

M32 = 0xFFFFFFFF
CONSTANTS = (0x61707865, 0x3320646E, 0x79622D32, 0x6B206574)  # "expand 32-byte k"


def _rotl(v: int, n: int) -> int:
    return ((v << n) | (v >> (32 - n))) & M32


def _quarter_round(s: list[int], a: int, b: int, c: int, d: int) -> None:
    s[a] = (s[a] + s[b]) & M32
    s[d] = _rotl(s[d] ^ s[a], 16)
    s[c] = (s[c] + s[d]) & M32
    s[b] = _rotl(s[b] ^ s[c], 12)
    s[a] = (s[a] + s[b]) & M32
    s[d] = _rotl(s[d] ^ s[a], 8)
    s[c] = (s[c] + s[d]) & M32
    s[b] = _rotl(s[b] ^ s[c], 7)


def _keystream_words(seed: int, stream: int):
    """ChaCha12 keystream as 32-bit words, under vogls' own seed expansion."""
    # Bytes 0..8 are the seed little-endian, the rest zero.
    key = seed.to_bytes(8, "little") + bytes(24)
    base = list(CONSTANTS)
    base += [int.from_bytes(key[i : i + 4], "little") for i in range(0, 32, 4)]
    base += [0, 0, stream & M32, (stream >> 32) & M32]

    counter = 0
    while True:
        state = list(base)
        state[12] = counter & M32
        state[13] = (counter >> 32) & M32
        work = list(state)
        for _ in range(6):  # ChaCha12 is 6 double rounds
            _quarter_round(work, 0, 4, 8, 12)
            _quarter_round(work, 1, 5, 9, 13)
            _quarter_round(work, 2, 6, 10, 14)
            _quarter_round(work, 3, 7, 11, 15)
            _quarter_round(work, 0, 5, 10, 15)
            _quarter_round(work, 1, 6, 11, 12)
            _quarter_round(work, 2, 7, 8, 13)
            _quarter_round(work, 3, 4, 9, 14)
        yield from [(w + s) & M32 for w, s in zip(work, state)]
        counter += 1


def _u64s(seed: int, stream: int):
    """The keystream as `u64`s: consecutive word pairs, low word first."""
    words = _keystream_words(seed, stream)
    while True:
        lo = next(words)
        hi = next(words)
        yield lo | (hi << 32)


def _samples(seed: int, stream: int, stddev: float, mean: float = 0.0, n: int = 16):
    """`n` Gaussian samples, discarding Box-Muller's second normal each time."""
    words = _u64s(seed, stream)
    out = []
    for _ in range(n):
        x1 = next(words)
        x2 = next(words)
        u1 = ((x1 >> 11) + 1) * 2.0**-53  # (0, 1]
        u2 = (x2 >> 11) * 2.0**-53  # [0, 1)
        z = math.sqrt(-2.0 * math.log(u1)) * math.cos(math.tau * u2)
        out.append(mean + stddev * z)
    return out


def _reference_uint(base, seed, stddev, mean=0.0, bits=8, stream=0) -> list[int]:
    """The integer kernel: round the *sample*, add and clamp as an integer."""
    maxv = (1 << bits) - 1
    noise = _samples(seed, stream, stddev, mean, n=len(base))
    return [
        min(max(int(x) + math.floor(n + 0.5), 0), maxv) for x, n in zip(base, noise)
    ]


# --------------------------------------------------------------------------- #
# 1. Pinned bytes
#
# Everything else in this file rests on these. They fail loudly if the RNG is
# swapped, Box-Muller is reordered, or the u64 -> f64 conversion changes.
# --------------------------------------------------------------------------- #

# `seed = 0xC0FFEE`, `stddev = 1`, `mean = 0`, added to an array of zeros -- so
# these *are* the raw Gaussian samples.
PINNED_FLOATS = [
    0.9509212623164226,
    0.14761179600715443,
    -0.12410517671152343,
    0.5075870177462608,
    -1.086672786806295,
    0.11701741401400406,
    -0.16422312002928663,
    1.1176248306554004,
]

# `seed = 7`, `stddev = 8`, `mean = 0`, on a `u8` array of 128s.
PINNED_U8 = [132, 109, 126, 129, 121, 138, 125, 135, 129, 116, 139, 151]


def test_pinned_float_samples() -> None:
    out = np.asarray(vg.Array(np.zeros(len(PINNED_FLOATS))).noise(1.0, seed=0xC0FFEE))

    # An RNG or Box-Muller change moves these by order 1, so a tight relative
    # tolerance still catches it while leaving room for libm's last bit.
    np.testing.assert_allclose(out, PINNED_FLOATS, rtol=1e-12, atol=0.0)


def test_pinned_float_samples_match_the_reference() -> None:
    assert _samples(0xC0FFEE, 0, 1.0, n=len(PINNED_FLOATS)) == pytest.approx(
        PINNED_FLOATS, rel=1e-12
    )


def test_pinned_uint_samples() -> None:
    src = np.full(len(PINNED_U8), 128, dtype=np.uint8)
    out = np.asarray(vg.Array(src).noise(8.0, seed=7))

    assert out.dtype == np.dtype(np.uint8)
    assert out.tolist() == PINNED_U8
    assert out.tolist() == _reference_uint(src, seed=7, stddev=8.0)


def test_a_longer_run_still_tracks_the_reference() -> None:
    # The pins above are short enough to read; this one crosses the 64-word
    # keystream buffer boundary, where the block counter has to advance.
    src = np.full(64, 1000, dtype=np.uint32)
    out = np.asarray(vg.Array(src).noise(30.0, mean=-5.0, seed=1234))

    assert out.tolist() == _reference_uint(
        src, seed=1234, stddev=30.0, mean=-5.0, bits=32
    )


# --------------------------------------------------------------------------- #
# Dtypes
# --------------------------------------------------------------------------- #


@pytest.mark.parametrize("dtype", [np.uint8, np.uint16, np.uint32, np.uint64])
def test_output_dtype_is_the_input_dtype(dtype) -> None:
    # Nothing widens: a u8 trace set stays u8 rather than costing 8x memory.
    src = np.full(16, 100, dtype=dtype)
    out = np.asarray(vg.Array(src).noise(5.0, seed=1))

    assert out.dtype == np.dtype(dtype)
    assert out.tolist() == _reference_uint(
        src, seed=1, stddev=5.0, bits=8 * np.dtype(dtype).itemsize
    )


def test_signed_input_stays_signed_and_may_go_negative() -> None:
    src = np.zeros(32, dtype=np.int64)
    out = np.asarray(vg.Array(src).noise(50.0, seed=2))

    assert out.dtype == np.dtype(np.int64)
    assert out.min() < 0 < out.max()


def test_float_input_stays_float() -> None:
    out = np.asarray(vg.Array(np.zeros(16)).noise(1.0, seed=3))
    assert out.dtype == np.dtype(np.float64)


# --------------------------------------------------------------------------- #
# 2. The array path
#
# An array is noised from stream 0 of the seed's keystream.
# --------------------------------------------------------------------------- #

# `seed = 99`, `stddev = 4`, `mean = 0`, on four zeros.
PINNED_STREAM_0 = [3, -2, -9, -2]


def test_pinned_stream_0_values() -> None:
    flat = np.asarray(vg.Array(np.zeros(4, dtype=np.int64)).noise(4.0, seed=99))
    assert flat.tolist() == PINNED_STREAM_0


def test_pinned_stream_0_values_match_the_reference() -> None:
    expected = [math.floor(n + 0.5) for n in _samples(99, 0, 4.0, n=4)]
    assert PINNED_STREAM_0 == expected


# --------------------------------------------------------------------------- #
# 3. Saturation boundaries
# --------------------------------------------------------------------------- #


def test_uint_output_saturates_at_both_rails() -> None:
    # Wrapping would turn a near-zero sample into a near-maximum one and inject
    # enormous data-dependent variance at the low end of the trace.
    src = np.asarray([0] * 64 + [255] * 64, dtype=np.uint8)
    out = np.asarray(vg.Array(src).noise(60.0, seed=4))

    assert out.min() >= 0
    assert out.max() <= 255
    # The clipping is actually exercised, so this is not a vacuous range check.
    assert (out[:64] == 0).any()
    assert (out[64:] == 255).any()


def test_an_enormous_stddev_still_stays_in_range() -> None:
    src = np.full(32, 7, dtype=np.uint16)
    out = np.asarray(vg.Array(src).noise(1e30, seed=6))

    assert out.min() >= 0
    assert out.max() <= 65535
    assert set(out.tolist()) == {0, 65535}


def test_signed_output_saturates_at_the_i64_rails() -> None:
    src = np.asarray([np.iinfo(np.int64).min, np.iinfo(np.int64).max], dtype=np.int64)
    out = np.asarray(vg.Array(src).noise(1e18, seed=8))

    assert out[0] >= np.iinfo(np.int64).min
    assert out[1] <= np.iinfo(np.int64).max


# --------------------------------------------------------------------------- #
# 4. Seeds
# --------------------------------------------------------------------------- #


def test_the_same_seed_is_bit_identical() -> None:
    src = np.zeros(32)
    a = np.asarray(vg.Array(src).noise(1.0, seed=42))
    b = np.asarray(vg.Array(src).noise(1.0, seed=42))

    # Any correlation between `a` and `b` reads 1.0, which looks like a result.
    np.testing.assert_array_equal(a, b)


def test_a_drawn_seed_differs_between_calls() -> None:
    src = np.zeros(32)
    c = np.asarray(vg.Array(src).noise(1.0))
    d = np.asarray(vg.Array(src).noise(1.0))

    # Genuinely independent realizations: "two noisy measurements of the same
    # operation" is what `seed=None` is for.
    assert not np.array_equal(c, d)


def test_stddev_changes_the_noise() -> None:
    src = np.zeros(32)
    assert not np.array_equal(
        np.asarray(vg.Array(src).noise(1.0, seed=42)),
        np.asarray(vg.Array(src).noise(2.0, seed=42)),
    )


# --------------------------------------------------------------------------- #
# 5. Degenerate and invalid parameters
# --------------------------------------------------------------------------- #


def test_zero_stddev_is_the_identity() -> None:
    # The noiseless baseline every SNR sweep starts from, so `for s in [0, ...]`
    # must not fail on its first iteration.
    src = np.asarray([-1.5, 0.0, 2.25, 1e300])
    out = np.asarray(vg.Array(src).noise(0.0, seed=1))
    np.testing.assert_array_equal(out, src)


def test_zero_stddev_adds_the_mean() -> None:
    src = np.asarray([0.0, 1.0, 2.0])
    out = np.asarray(vg.Array(src).noise(0, mean=2.5, seed=1))
    np.testing.assert_array_equal(out, src + 2.5)


def test_zero_stddev_rounds_the_mean_on_integer_input() -> None:
    src = np.full(4, 10, dtype=np.uint8)
    assert np.asarray(vg.Array(src).noise(0, mean=2.5, seed=1)).tolist() == [13] * 4
    assert np.asarray(vg.Array(src).noise(0, mean=-2.5, seed=1)).tolist() == [8] * 4


def test_a_sub_lsb_stddev_on_integer_input_is_accepted() -> None:
    # Degenerate, not an error: at stddev = 0.3 most samples round to no change
    # and the rest to +-1, so `stddev` stops describing the output. The user who
    # wants a sub-LSB floor promotes to `Float` themselves.
    src = np.full(256, 100, dtype=np.uint8)
    out = np.asarray(vg.Array(src).noise(0.3, seed=1))

    assert set(out.tolist()) <= {99, 100, 101}
    assert (out == 100).sum() > len(out) // 2


def test_a_negative_stddev_raises_on_the_noise_call() -> None:
    # Box-Muller is symmetric, so a negative stddev would be silently
    # indistinguishable from its absolute value.
    with pytest.raises(ValueError, match="non-negative"):
        vg.Array(np.zeros(4)).noise(-1.0)


@pytest.mark.parametrize("bad", [float("nan"), float("inf"), float("-inf")])
def test_a_non_finite_stddev_raises_on_the_noise_call(bad) -> None:
    with pytest.raises(ValueError, match="finite"):
        vg.Array(np.zeros(4)).noise(bad)


@pytest.mark.parametrize("bad", [float("nan"), float("inf"), float("-inf")])
def test_a_non_finite_mean_raises_on_the_noise_call(bad) -> None:
    # A NaN parameter would poison the entire output array.
    with pytest.raises(ValueError, match="mean must be finite"):
        vg.Array(np.zeros(4)).noise(1.0, mean=bad)


def test_an_empty_input_gives_an_empty_output() -> None:
    out = np.asarray(vg.Array(np.zeros(0)).noise(1.0, seed=1))
    assert out.tolist() == []


def test_float_propagates_nan_and_infinities() -> None:
    # A deliberate divergence from `quantize`, which maps NaN -> 0. Rewriting a
    # NaN here would hide corrupt input inside a plausible-looking measurement.
    src = np.asarray([float("nan"), float("inf"), float("-inf"), 0.0])
    out = np.asarray(vg.Array(src).noise(1.0, seed=1))

    assert math.isnan(out[0])
    assert out[1] == float("inf")
    assert out[2] == float("-inf")
    assert math.isfinite(out[3])


# --------------------------------------------------------------------------- #
# 6. Statistical sanity
#
# The only test here that catches Box-Muller being wrong by a factor of sqrt(2).
# --------------------------------------------------------------------------- #


def test_sample_mean_and_variance_converge() -> None:
    n = 200_000
    out = np.asarray(vg.Array(np.zeros(n)).noise(3.0, mean=1.0, seed=20250101))

    # The standard error of the mean is 3/sqrt(n) ~= 0.0067, so 0.05 is ~7
    # sigma: tight enough to catch a scale error, loose enough not to flake.
    assert out.mean() == pytest.approx(1.0, abs=0.05)
    assert out.var() == pytest.approx(9.0, rel=0.02)


def test_different_seeds_are_uncorrelated() -> None:
    a = np.asarray(vg.Array(np.zeros(50_000)).noise(1.0, seed=31337))
    b = np.asarray(vg.Array(np.zeros(50_000)).noise(1.0, seed=31338))

    # Correlation between traces is the failure mode that reads downstream as
    # leakage, so it is worth asserting on directly.
    assert abs(np.corrcoef(a, b)[0, 1]) < 0.02


# --------------------------------------------------------------------------- #
# 7. Bits input
# --------------------------------------------------------------------------- #


def test_bit_vector_input_is_rejected() -> None:
    # Bit vectors have no numeric value to add noise to; quantize them first.
    with pytest.raises(ValueError):
        vg.Array.random_bits(8, 8, seed=1).noise(1.0)


def test_wide_bit_vector_input_is_rejected_too() -> None:
    with pytest.raises(ValueError):
        vg.Array.random_bits(8, 128, seed=1).noise(1.0)


def test_quantizing_first_is_the_way_in_from_bits() -> None:
    bits = vg.Array.random_bits(32, 8, seed=1)
    out = np.asarray(bits.quantize(output_dtype="u8").noise(10.0, seed=1))

    assert out.dtype == np.dtype(np.uint8)
    assert len(out) == 32


# --------------------------------------------------------------------------- #
# Downstream consumers
# --------------------------------------------------------------------------- #


def test_noisy_output_feeds_the_aggregators() -> None:
    # noise -> quantize -> statistic is the SNR-sweep chain this node exists for.
    a = vg.Array(np.zeros(64)).noise(1.0, seed=1).quantize(output_dtype="u16")
    b = vg.Array(np.zeros(64)).noise(1.0, seed=2).quantize(output_dtype="u16")

    assert isinstance(vg.welch_t_test(a, b).extract(float), float)
    assert isinstance(vg.pearson_corr(a, b).extract(float), float)


def test_noise_is_not_a_terminal_dtype() -> None:
    # Unlike `quantize`, the output dtype is the input dtype, so the nodes that
    # refuse a narrowed width are still reachable afterwards.
    src = np.full(8, 3, dtype=np.uint64)
    assert vg.Array(src).noise(1.0, seed=1).expand() is not None
