"""The package version matches the installed distribution."""

from importlib.metadata import version

import pando


def test_version_matches_distribution() -> None:
    """``pando.__version__`` comes from Cargo.toml, as does the wheel's version."""
    assert pando.__version__ == version("pando-db")
