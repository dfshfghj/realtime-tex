//! The real LuaLaTeX server replays independent TikZ statements without changing their drawing.

use rtex_core::engine::FastServer;
use rtex_core::texlive::TexLive;
use rtex_dl::DisplayList;
use serde_json::json;
use std::fs;

const PREAMBLE: &str =
    "\\documentclass{article}\n\\usepackage{amsmath,tikz}\n\\usetikzlibrary{arrows.meta}\n\\definecolor{curveink}{RGB}{22,100,197}\n";

fn drawing(server: &mut FastServer, src: &str) -> DisplayList {
    let (result, _) = server.compile(1, src).unwrap();
    assert!(result.status.starts_with("ok"), "{result:?}");
    result.dl.unwrap()
}

#[test]
fn tikz_paths_replay_native_nodes_and_recompute_picture_bounds() {
    if std::env::var_os("RTEX_DISABLE_TIKZ_PATH_CACHE").as_deref() == Some("1".as_ref()) {
        return;
    }
    let Ok(tl) = TexLive::discover() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("rtex-tikz-paths-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let mut server = FastServer::spawn_with(&tl, &root, &root, PREAMBLE, 1, None, true).unwrap();
    let context = json!({"kind":"env","name":"tikzpicture"});
    server.set_context(1, &context).unwrap();
    let source = r"\begin{tikzpicture}[scale=0.8,samples=40,domain=0:6]
  \draw[thick,curveink,dashed] plot (\x,
    {0.02*\x^2 + 0.1}); \fill[red!70] (0,0) circle (0.2);
  % A comment containing a semicolon ; is not a path boundary.
  \draw[->,thick] (-1,-1) -- (12,3);
  \node at (0,1) {$\sin x$};
  \foreach \tick/\ticktext in {0/0, 1/{\pi/2}, 3/3} {
    \draw (\tick,0) -- (\tick,-0.1) node[below,font=\tiny] {$\ticktext$};
  }
\end{tikzpicture}";
    let edited = source.replace("(12,3)", "(4,2)");
    let cold = drawing(&mut server, source);
    // Contexts are reinstalled on a layout update. The normalized state still matches.
    server.set_context(1, &context).unwrap();
    let hot = drawing(&mut server, &edited);
    let baseline = drawing(&mut server, &format!("% no path replay\n{edited}"));
    assert_eq!(hot, baseline);
    assert_ne!(
        cold.lines, hot.lines,
        "changing the extent should change the layout"
    );
    assert_eq!(drawing(&mut server, source), cold);
    let inserted = edited.replace("  \\node", "  \\draw[red] (-2,0) -- (0,1);\n  \\node");
    assert_eq!(
        drawing(&mut server, &inserted),
        drawing(&mut server, &format!("% no path replay\n{inserted}"))
    );
    let with_scope = edited
        .replace("  \\node", "  \\begin{scope}[shift={(1,0)}]\n  \\node")
        .replace("\\end{tikzpicture}", "  \\end{scope}\n\\end{tikzpicture}");
    assert_eq!(
        drawing(&mut server, &with_scope),
        drawing(&mut server, &format!("% no path replay\n{with_scope}"))
    );
    let with_macro = edited.replace(r"\sin x", r"\thepage");
    assert_eq!(
        drawing(&mut server, &with_macro),
        drawing(&mut server, &format!("% no path replay\n{with_macro}"))
    );
    let with_anchor = edited
        .replace(r"\node at (0,1)", r"\node (label) at (0,1)")
        .replace(r"\foreach", "\\draw (0,0) -- (label);\n  \\foreach");
    assert_eq!(
        drawing(&mut server, &with_anchor),
        drawing(&mut server, &format!("% no path replay\n{with_anchor}"))
    );
    server.shutdown().unwrap();
    let trace = fs::read_to_string(root.join("rtex-serve-g1.trace")).unwrap();
    let cache_activity: Vec<_> = trace
        .lines()
        .filter(|line| line.contains("tikz paths req"))
        .collect();
    assert_eq!(cache_activity.len(), 5, "{trace}");
    assert!(cache_activity[1].ends_with("hits 4 misses 1"), "{trace}");
    assert!(cache_activity[2].ends_with("hits 5 misses 0"), "{trace}");
    assert!(cache_activity[3].ends_with("hits 5 misses 1"), "{trace}");
    assert!(cache_activity[4].ends_with("hits 0 misses 0"), "{trace}");
    fs::remove_dir_all(root).unwrap();
}
