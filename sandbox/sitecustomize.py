"""Copy pre-warmed Matplotlib font cache into writable $MPLCONFIGDIR on startup."""

from __future__ import annotations

import glob
import os
import shutil

_mpl_dir = os.environ.get("MPLCONFIGDIR")
if _mpl_dir and os.path.isdir("/opt/matplotlib"):
    try:
        os.makedirs(_mpl_dir, exist_ok=True)
        for _src in glob.glob("/opt/matplotlib/fontlist-*.json"):
            _dst = os.path.join(_mpl_dir, os.path.basename(_src))
            if not os.path.exists(_dst):
                shutil.copy2(_src, _dst)
    except OSError:
        pass
