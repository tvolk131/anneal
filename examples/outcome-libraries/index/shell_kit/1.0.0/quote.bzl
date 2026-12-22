"""Shell quoting for commands assembled in Starlark."""

def quote(text):
    """Single-quote `text` for a POSIX shell."""
    return "'" + text.replace("'", "'\"'\"'") + "'"
