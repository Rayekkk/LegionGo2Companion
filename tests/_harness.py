# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

"""The plugin's folder for the tests, and an end for a run that hangs: after 8 minutes it exits with every thread's
stack instead of stalling CI. A test that needs either imports this first.
"""

import faulthandler
import os

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HANG_SECONDS = 480

faulthandler.dump_traceback_later(HANG_SECONDS, exit=True)
