#!/usr/bin/env python3
"""Keep production database connection constructors in the Core Database host."""
import re
from pathlib import Path

root = Path(__file__).resolve().parent.parent
constructors = re.compile(
    r"\b(?:Database|DatabaseConnection|(?:Pg|Sqlite|MySql|Any)(?:Pool|PoolOptions|Connection)|"
    r"Connection)\s*::\s*(?:connect(?:_lazy|_with|_lazy_with)?|open(?:_with_flags|_in_memory)?)\s*\("
)
violations = []
for path in sorted((root / "src").rglob("*.rs")):
    if path == root / "src/lib.rs":
        continue
    source = path.read_text()
    for match in constructors.finditer(source):
        number = source.count("\n", 0, match.start()) + 1
        violations.append(f"{path.relative_to(root)}:{number}")
if violations:
    raise SystemExit(
        "Database connections belong to the Database module's StorageHost:\n"
        + "\n".join(violations)
    )
