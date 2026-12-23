//! Proc-macro front end for `#[lamellar::main]` / `#[lamellar::test]`. The
//! launch code generation lives in `hpc_launch_codegen`, shared with
//! `hpc_launch_impl`; this crate supplies lamellar's settings (the `LAMELLAR`
//! environment prefix, backend/executor/... flags, libfabric environment) and
//! wraps the program body in lamellar's world-build / application timers.

use hpc_launch_codegen::{self as codegen, ExtraFlag, LaunchConfig, Launcher, MainBody};
use proc_macro::TokenStream;
use quote::quote;
use syn::{ItemFn, parse_macro_input};

#[cfg(not(any(feature = "use-prterun", feature = "use-srun")))]
compile_error!(
    "Either feature \"use-prterun\" or \"use-srun\" must be enabled for the lamellar_main proc macros."
);
/// With both features the generated `main` carries both launchers and picks at run time (`prterun` unless
/// `<PREFIX>_LAUNCHER=srun`); with one, that launcher is fixed at compile time.
#[cfg(all(feature = "use-prterun", feature = "use-srun"))]
const LAUNCHER: Launcher = Launcher::Dynamic;
#[cfg(all(feature = "use-srun", not(feature = "use-prterun")))]
const LAUNCHER: Launcher = Launcher::Srun;
#[cfg(all(feature = "use-prterun", not(feature = "use-srun")))]
const LAUNCHER: Launcher = Launcher::Prterun;

/// Lamellar's launch settings. A literal `with_lamellae(Backend::..)` in `main` takes precedence over launch flags
/// for child environment defaults. Dynamic backend selection is still checked at runtime before fabric opening.
fn config(explicit_backend: Option<&str>) -> LaunchConfig {
    let mut cfg = LaunchConfig::new(
        "lamellar_main",
        "LAMELLAR",
        quote! { ::lamellar },
        LAUNCHER,
        cfg!(feature = "with-salloc"),
    );
    cfg.extra_flags = vec![
        ExtraFlag {
            flag: "--lamellae",
            local: "lamellae",
            env_var: "LAMELLAR_BACKEND",
        },
        ExtraFlag {
            flag: "--cmd-queue",
            local: "cmd_queue",
            env_var: "LAMELLAR_CMD_QUEUE",
        },
        ExtraFlag {
            flag: "--batcher",
            local: "batcher",
            env_var: "LAMELLAR_BATCHER",
        },
        ExtraFlag {
            flag: "--executor",
            local: "executor",
            env_var: "LAMELLAR_EXECUTOR",
        },
        ExtraFlag {
            flag: "--heap-size",
            local: "heap_size",
            env_var: "LAMELLAR_HEAP_SIZE",
        },
    ];
    cfg.help_extra = quote! {
        println!("  --lamellae <name>      lamellae backend for the launched job [env: LAMELLAR_BACKEND]");
        println!("      available: {} (default: {})", ::lamellar::available_backends().join(", "), ::lamellar::compiled_default_backend());
        if ::lamellar::available_backends().iter().any(|b| *b == "libfabric-basic" || *b == "libfabric-safe-basic") {
            println!("      libfabric-basic and libfabric-safe-basic are deprecated (removed in 0.10): use libfabric");
        }
        println!("  --cmd-queue <variant>  command queue protocol for the launched job [env: LAMELLAR_CMD_QUEUE]");
        println!("      available: batched, get (default), geteager, getslots, put, putslots, puteager");
        println!("  --batcher <variant>    active-message batcher for the launched job [env: LAMELLAR_BATCHER]");
        println!("      available: auto (default: stream on shmem, adaptive elsewhere), adaptive, stream, simple, direct, team_am, vec_simple (experimental), vec_team_am (experimental)");
        println!("  --executor <variant>   executor used during execution for the launched job [env: LAMELLAR_EXECUTOR]");
        println!("      available: lamellar (default), single_thread, smol, tokio (deprecated; if tokio-executor feature enabled)");
        println!("  --heap-size <bytes>    initial size of the RDMAable runtime memory pool [env: LAMELLAR_HEAP_SIZE]");
    };
    cfg.single_pe_default = quote! { ::lamellar::config().backend == "local" };
    let explicit_backend = match explicit_backend {
        Some(backend) => quote! { Some(#backend) },
        None => quote! { None::<&str> },
    };
    cfg.extra_launcher_env = quote! {
        let __explicit_backend: Option<&str> = #explicit_backend;
        let __launch_backend = __explicit_backend.map(str::to_owned)
            .unwrap_or_else(|| lamellae.clone().unwrap_or_else(|| ::lamellar::config().backend.clone()));
        // Child-only env: process env mutation here or at world construction is not safe in general. This main
        // self-launch hook is bypassed by external launchers and #[lamellar::test], which need pre-start exports.
        ::lamellar::configure_libfabric_launch_env(&mut launcher_cmd, &__launch_backend);

        // The `local` backend has no communication: every process it launches is its own 1-PE world. It is only
        // the default when no other backend was compiled in, so more than one PE on it is never what was meant.
        // A default `local` becomes `shmem` on a single node; an explicit `local` (flag or environment) is only warned about.
        {
            let total_pes = pes.or_else(|| pes_per_node.map(|p| p * nodes.unwrap_or(1))).unwrap_or(1);
            let backend = lamellae.clone().unwrap_or_else(|| ::lamellar::config().backend.clone());
            if __explicit_backend.is_none() && total_pes > 1 && backend == "local" {
                let backend_chosen = lamellae.is_some() || std::env::var_os("LAMELLAR_BACKEND").is_some();
                if backend_chosen {
                    eprintln!("lamellar_main: warning: the `local` backend does not connect PEs, so {} PEs will each run as an independent 1-PE world; pass --lamellae shmem (single node) or a network backend", total_pes);
                } else if nodes.unwrap_or(1) <= 1 {
                    eprintln!("lamellar_main: no network backend is compiled in; using `shmem` for {} PEs (pass --lamellae to choose another)", total_pes);
                    launcher_cmd.env("LAMELLAR_BACKEND", "shmem");
                } else {
                    eprintln!("lamellar_main: warning: no network backend is compiled in, so the default `local` backend cannot connect {} PEs across {} nodes; build with a network backend", total_pes, nodes.unwrap_or(1));
                }
            }
        }
    };
    cfg
}

/// Backend named by a literal `with_lamellae(Backend::X)` argument, if recognizable. This is a launch hint, not a
/// safety invariant; dynamic selection and external launches must also pass the runtime's read-only validation.
fn explicit_backend(func: &ItemFn) -> Option<&'static str> {
    let text = quote!(#func).to_string();
    let call = text.find("with_lamellae")?;
    let rest = &text[call + "with_lamellae".len()..];
    let rest = rest.trim_start().strip_prefix('(')?.trim_start();
    // only the call's own argument: a variable there is not a literal backend
    let rest = &rest[..rest.find(')')?];
    // "Backend :: X" or "lamellar :: Backend :: X" -- tokens are stringified with spaces around "::"
    let mut parts = rest.split("::").map(str::trim);
    let mut prev = parts.next()?;
    for part in parts {
        if prev.ends_with("Backend") {
            let variant: String = part
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            return match variant.as_str() {
                "LibfabricSafeBasic" => Some("libfabric-safe-basic"),
                "LibfabricBasic" => Some("libfabric-basic"),
                "Libfabric" => Some("libfabric"),
                "Rofi" | "RofiC" => Some("rofi_c"),
                "UcxBasic" => Some("ucx-basic"),
                "Ucx" => Some("ucx"),
                "Local" => Some("local"),
                "ShmemDistEmu" => Some("shmem-dist-emu"),
                "Shmem" => Some("shmem"),
                _ => None,
            };
        }
        prev = part;
    }
    None
}

// Find the LamellarWorldBuilder::new()...build() statement and split the
// block around it so we can emit a separate timer for world construction
// and one for the application code that follows. If the whole fn body is
// wrapped in a single bare/unsafe block (as many examples do), that
// wrapper is itself the only top-level statement and would otherwise be
// misidentified as "the world build statement" (its stringified tokens
// contain "LamellarWorldBuilder" too, since it contains everything) --
// leaving nothing after it to time. So unwrap lone wrapper blocks first
// and split on the statements actually inside them, then rebuild the
// same wrapper around the timed result.
fn unwrap_single_block(stmts: &[syn::Stmt]) -> Option<(bool, &syn::Block)> {
    if stmts.len() != 1 {
        return None;
    }
    match &stmts[0] {
        syn::Stmt::Expr(syn::Expr::Unsafe(e), _) => Some((true, &e.block)),
        syn::Stmt::Expr(syn::Expr::Block(e), _) if e.label.is_none() => Some((false, &e.block)),
        _ => None,
    }
}

fn build_timed_body(stmts: &[syn::Stmt]) -> proc_macro2::TokenStream {
    if let Some((is_unsafe, inner_block)) = unwrap_single_block(stmts) {
        let inner = build_timed_body(&inner_block.stmts);
        return if is_unsafe {
            quote! { unsafe { #inner } }
        } else {
            quote! { { #inner } }
        };
    }

    let world_build_idx = stmts
        .iter()
        .position(|stmt| quote!(#stmt).to_string().contains("LamellarWorldBuilder"));

    if let Some(idx) = world_build_idx {
        let pre = &stmts[..idx];
        let world_stmt = &stmts[idx];
        let post = &stmts[idx + 1..];
        // The statements after the world build run inside a block so that the world is dropped (on every PE)
        // before the application time is printed. The block's value is the body's value: for a `main` that
        // returns `Result`, the trailing `Ok(())` (or `Err`) is the last statement of `post` and must reach the
        // caller, so the block is bound to a name and returned after the timing print. A unit body yields `()`
        // the same way.
        quote! {
            #(#pre)*
            let __lamellar_world_build_start = std::time::Instant::now();
            let mut __lamellar_app_start;
            let __lamellar_main_result = {
                #world_stmt
                if ::lamellar::env_var::env_flag("LAMELLAR_MAIN_TIME") {
                    println!("[LAMELLAR_MAIN] world build time: {:?}", __lamellar_world_build_start.elapsed());
                }
                __lamellar_app_start = std::time::Instant::now();
                #(#post)*
            }; // the world is dropped here, before the application time is printed, which matters for accurate timing
            if ::lamellar::env_var::env_flag("LAMELLAR_MAIN_TIME") {
                println!("[LAMELLAR_MAIN] application time: {:?}", __lamellar_app_start.elapsed());
            }
            __lamellar_main_result
        }
    } else {
        quote! {
            #(#stmts)*
        }
    }
}

#[proc_macro_attribute]
pub fn main(_args: TokenStream, item: TokenStream) -> TokenStream {
    let func = parse_macro_input!(item as ItemFn);
    let cfg = config(explicit_backend(&func));

    let (pre, post) = if cfg!(feature = "enable-prof") {
        (
            quote! { ::lamellar::init_prof_bt!(); },
            quote! { ::lamellar::fini_prof!(); },
        )
    } else {
        (quote! {}, quote! {})
    };
    let body = MainBody {
        pre,
        body: build_timed_body(&func.block.stmts),
        post,
    };
    let expanded = codegen::expand_main(&cfg, &func, body);
    // LI-01: the launcher code hpc_launch_codegen 0.1.1 generates divides rounding up as `(p + n - 1) / n`, which
    // `clippy::manual_div_ceil` reports in the user's crate (the code carries the user's spans). The generated code is
    // not the user's to change, so the lint is allowed on the generated `main` (the in-repo codegen uses `div_ceil`
    // from its next release on).
    match syn::parse2::<ItemFn>(expanded.clone()) {
        Ok(mut item) => {
            item.attrs
                .push(syn::parse_quote! { #[allow(clippy::manual_div_ceil)] });
            TokenStream::from(quote! { #item })
        }
        Err(_) => TokenStream::from(expanded),
    }
}

#[proc_macro_attribute]
pub fn test(_args: TokenStream, item: TokenStream) -> TokenStream {
    let func = parse_macro_input!(item as ItemFn);
    TokenStream::from(codegen::expand_test(&config(None), &func))
}

#[cfg(test)]
mod tests {
    use super::{ItemFn, codegen, config, explicit_backend};

    #[test]
    fn literal_backend_hints_include_rofi() {
        for (variant, expected) in [
            ("LibfabricSafeBasic", "libfabric-safe-basic"),
            ("LibfabricBasic", "libfabric-basic"),
            ("Libfabric", "libfabric"),
            ("RofiC", "rofi_c"),
            ("UcxBasic", "ucx-basic"),
            ("Local", "local"),
        ] {
            let func: ItemFn = syn::parse_str(&format!(
                "fn main() {{ LamellarWorldBuilder::new().with_lamellae(lamellar::Backend::{variant}).build(); }}"
            )).unwrap();
            assert_eq!(explicit_backend(&func), Some(expected));
            let cfg = config(explicit_backend(&func));
            syn::parse2::<ItemFn>(codegen::expand_main(
                &cfg,
                &func,
                codegen::default_main_body(&cfg, &func),
            ))
            .expect("main environment setup must expand to valid Rust");
        }
        let func: ItemFn = syn::parse_quote! { fn main() { builder.with_lamellae(backend); } };
        assert_eq!(explicit_backend(&func), None);
    }
}
