//! ファイル名・拡張子ごとのアイコン（Nerd Font）と色の表。生成した値なので手で並べ替えない。
//!
//! アイコンと色はnvim-web-deviconsの定義から選んで写した。そのライセンス表記:
//!
//! MIT License
//!
//! Copyright (c) 2023 nvim-tree
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.

/// 拡張子（小文字）ごとのアイコンと色。
pub const BY_EXTENSION: &[(&str, &str, &str)] = &[
    ("7z", "", "#ECA517"),
    ("astro", "", "#E23F67"),
    ("bash", "", "#89E051"),
    ("bat", "", "#C1F12E"),
    ("c", "", "#599EFF"),
    ("cjs", "", "#CBCB41"),
    ("conf", "", "#6D8086"),
    ("cpp", "", "#519ABA"),
    ("cs", "󰌛", "#596706"),
    ("css", "", "#663399"),
    ("csv", "", "#89E051"),
    ("dart", "", "#03589C"),
    ("diff", "", "#41535B"),
    ("dll", "", "#4D2C0B"),
    ("dockerfile", "󰡨", "#458EE6"),
    ("el", "", "#8172BE"),
    ("env", "", "#FAF743"),
    ("ex", "", "#B88CD9"),
    ("exe", "", "#9F0500"),
    ("exs", "", "#B88CD9"),
    ("fish", "", "#4D5A5E"),
    ("gif", "", "#A074C4"),
    ("go", "", "#00ADD8"),
    ("graphql", "", "#E535AB"),
    ("gz", "", "#ECA517"),
    ("h", "", "#A074C4"),
    ("hpp", "", "#A074C4"),
    ("hs", "", "#A074C4"),
    ("html", "", "#E44D26"),
    ("ico", "", "#CBCB41"),
    ("ini", "", "#6D8086"),
    ("java", "", "#CC3E44"),
    ("jl", "", "#A270BA"),
    ("jpeg", "", "#A074C4"),
    ("jpg", "", "#A074C4"),
    ("js", "", "#CBCB41"),
    ("json", "", "#CBCB41"),
    ("jsonc", "", "#CBCB41"),
    ("jsx", "", "#20C2E3"),
    ("kt", "", "#7F52FF"),
    ("lock", "", "#BBBBBB"),
    ("log", "󰌱", "#DDDDDD"),
    ("lua", "", "#51A0CF"),
    ("md", "", "#DDDDDD"),
    ("mjs", "", "#F1E05A"),
    ("ml", "", "#E37933"),
    ("mp3", "", "#00AFFF"),
    ("mp4", "", "#FD971F"),
    ("nix", "", "#7EBAE4"),
    ("org", "", "#77AA99"),
    ("patch", "", "#41535B"),
    ("pdf", "", "#B30B00"),
    ("php", "", "#A074C4"),
    ("png", "", "#A074C4"),
    ("ps1", "󰨊", "#4273CA"),
    ("py", "", "#FFBC03"),
    ("r", "󰟔", "#2266BA"),
    ("rb", "", "#701516"),
    ("rs", "", "#DEA584"),
    ("sass", "", "#F55385"),
    ("scala", "", "#CC3E44"),
    ("scss", "", "#F55385"),
    ("sh", "", "#4D5A5E"),
    ("so", "", "#DCDDD6"),
    ("sql", "", "#DAD8D8"),
    ("svelte", "", "#FF3E00"),
    ("svg", "󰜡", "#FFB13B"),
    ("swift", "", "#E37933"),
    ("tex", "", "#3D6117"),
    ("tf", "", "#5F43E9"),
    ("toml", "", "#9C4221"),
    ("ts", "", "#519ABA"),
    ("tsx", "", "#1354BF"),
    ("txt", "󰈙", "#89E051"),
    ("vim", "", "#019833"),
    ("vue", "", "#8DC149"),
    ("wasm", "", "#5C4CDB"),
    ("wav", "", "#00AFFF"),
    ("webp", "", "#A074C4"),
    ("xml", "󰗀", "#E37933"),
    ("xz", "", "#ECA517"),
    ("yaml", "", "#D70000"),
    ("yml", "", "#D70000"),
    ("zig", "", "#F69A1B"),
    ("zip", "", "#ECA517"),
    ("zsh", "", "#89E051"),
];

/// ファイル名（小文字）ごとのアイコンと色。拡張子より優先する。
pub const BY_NAME: &[(&str, &str, &str)] = &[
    (".bashrc", "", "#89E051"),
    (".editorconfig", "", "#FFF2F2"),
    (".env", "", "#FAF743"),
    (".gitattributes", "", "#F54D27"),
    (".gitignore", "", "#F54D27"),
    (".gitmodules", "", "#F54D27"),
    (".prettierrc", "", "#4285F4"),
    (".zshrc", "", "#89E051"),
    ("docker-compose.yml", "󰡨", "#458EE6"),
    ("dockerfile", "󰡨", "#458EE6"),
    ("go.mod", "", "#00ADD8"),
    ("go.sum", "", "#00ADD8"),
    ("justfile", "", "#6D8086"),
    ("license", "", "#D0BF41"),
    ("makefile", "", "#6D8086"),
    ("package-lock.json", "", "#7A0D21"),
    ("package.json", "", "#E8274B"),
    ("readme.md", "󰂺", "#EDEDED"),
    ("tsconfig.json", "", "#519ABA"),
];
