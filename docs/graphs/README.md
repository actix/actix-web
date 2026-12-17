# Actix Ecosystem Dependency Graphs

Each arrow points from a crate to a direct dependency. Dashed arrows mark dependencies declared with `optional = true`, even when a default feature enables them. The graphs omit build and development dependencies.

- [Web workspace](web-only.dot) shows dependencies between members of this workspace.
- [Net workspace](net-only.dot) shows members of [actix-net](https://github.com/actix/actix-net) and their dependencies on `tokio` and `tokio-util`.
- [Web focus](web-focus.dot) starts at the `actix-web` crate and follows dependencies within both workspaces.

Blue boxes identify Actix Web crates, green boxes identify Actix Net crates, and purple boxes identify Tokio crates.

## Rendering

The [wiki](https://github.com/actix/actix-web/wiki/Dependency-Graph) stores the rendered SVGs in its `graphs/` directory. To regenerate them with [Graphviz](https://graphviz.org/), run these commands from the repository root. Set `wiki` to the path of your local clone of `https://github.com/actix/actix-web.wiki.git`.

```sh
wiki=../actix-web.wiki
for f in docs/graphs/*.dot; do
    dot -Tsvg "$f" -o "$wiki/graphs/$(basename "$f" .dot).svg"
done
```

Commit and push the SVGs in the wiki repository separately from the DOT files.
