"""Resolve a package's public names on first use.

`import SnowMapPy` then costs a few milliseconds: numba, rasterio, geopandas and the Earth
Engine client are imported only by the functions that need them.
"""
import importlib


def lazy(package, where):
    """Return `(__getattr__, __all__)` for `package`.

    `where` maps a submodule (".core") to the names it provides. A submodule itself is also
    reachable as an attribute (`SnowMapPy.core`), as it was when everything was imported eagerly.
    """
    home = {name: module for module, names in where.items() for name in names}

    def __getattr__(name):
        try:
            module = importlib.import_module(home.get(name, f".{name}"), package)
        except ModuleNotFoundError as e:
            if name in home or e.name != f"{package}.{name}":
                raise
            raise AttributeError(f"module {package!r} has no attribute {name!r}") from None
        return getattr(module, name) if name in home else module

    return __getattr__, list(home)
