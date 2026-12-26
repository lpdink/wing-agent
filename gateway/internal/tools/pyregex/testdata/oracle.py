"""Report reference string-search outcomes for JSON requests on stdin."""

import json
import re
import sys
import warnings

assert sys.version_info[:2] == (3, 12), sys.version
warnings.simplefilter("ignore", FutureWarning)

results = []
for case in json.load(sys.stdin):
    try:
        pattern = re.compile(case["Pattern"])
        results.append({"Matches": [bool(pattern.search(s)) for s in case["Inputs"]]})
    except (re.error, ValueError, OverflowError, TypeError) as error:
        results.append({"Error": str(error)})
json.dump(results, sys.stdout)
