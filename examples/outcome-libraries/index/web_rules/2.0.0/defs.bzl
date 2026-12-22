"""Static HTML pages written by a deterministic genrule."""

load("@shell//:quote.bzl", "quote")

def static_page(name, title, body = ""):
    """`<name>.html` containing `title` and `body`."""
    html = "<html><head><title>" + title + "</title></head><body><h1>" + title + "</h1>" + body + "</body></html>"
    genrule(
        name = name,
        outs = [name + ".html"],
        toolchains = ["posix-runtime"],
        cmd = "printf '%s\\n' " + quote(html) + " > " + name + ".html",
        deterministic = True,
    )
