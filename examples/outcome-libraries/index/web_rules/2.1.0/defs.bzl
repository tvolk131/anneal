"""Static HTML pages written by a deterministic genrule."""

load("@shell//:quote.bzl", "join")
load("//:lang.bzl", "DEFAULT_LANG")

def static_page(name, title, body = "", lang = DEFAULT_LANG):
    """`<name>.html` containing `title` and `body`; `lang` is new in 2.1.0."""
    html = "<html lang=\"" + lang + "\"><head><title>" + title + "</title></head><body><h1>" + title + "</h1>" + body + "</body></html>"
    genrule(
        name = name,
        outs = [name + ".html"],
        toolchains = ["posix-runtime"],
        cmd = join(["printf", "%s\\n", html]) + " > " + name + ".html",
        deterministic = True,
    )
