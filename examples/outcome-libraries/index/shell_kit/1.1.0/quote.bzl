"""Shell quoting for commands assembled in Starlark."""

def quote(text):
    """Single-quote `text` for a POSIX shell."""
    return "'" + text.replace("'", "'\"'\"'") + "'"

def join(words):
    """Quote every word and join them with spaces (new in 1.1.0)."""
    return " ".join([quote(w) for w in words])
