use regex::Regex;
use std::io::BufRead;

fn read_lines<P>(filename: P) -> std::io::Result<std::io::Lines<std::io::BufReader<std::fs::File>>>
where
    P: AsRef<std::path::Path>,
{
    let file = std::fs::File::open(filename)?;
    Ok(std::io::BufReader::new(file).lines())
}

pub fn read_file(filepath: &str) -> (Vec<String>, Vec<String>) {
    let mut inlined_funcs_proto = Vec::new();
    let mut inlined_funcs_impl = Vec::new();
    if let Ok(lines) = read_lines(filepath) {
        let mut keep = false;
        let mut curr_func = String::new();
        for oline in lines {
            match oline {
                Ok(line) => {
                    if let Some(stripped_line) = line.strip_prefix("static inline") {
                        keep = true;
                        if let Some(idx) = line.find('{') {
                            curr_func.push_str(&stripped_line[..idx]);
                            curr_func.push(';');
                        } else {
                            curr_func.push_str(stripped_line);
                        }
                    } else if keep {
                        if let Some(idx) = line.find('{') {
                            if !line.starts_with('{') {
                                curr_func.push(' ');
                            }
                            curr_func.push_str(line[0..idx].trim());
                            curr_func.push(';');
                            if let Some((proto, body)) = generate_wrapper_proto_and_body(&curr_func)
                            {
                                inlined_funcs_proto.push(proto);
                                inlined_funcs_impl.push(body);
                            } else {
                                // No wrapper is better than a broken prototype in fabric_sys.h, which fails the whole
                                // build; only this one inline function is then missing from the Rust bindings.
                                println!(
                                    "cargo::warning=lamellar-libfabric-src: no wrapper for the static inline function \
                                     `{}` in {filepath}: its declaration was not understood",
                                    curr_func.trim()
                                );
                            }
                            curr_func = String::new();
                            keep = false;
                        } else {
                            curr_func.push(' ');
                            curr_func.push_str(line.trim());
                        }
                    }
                }
                Err(_) => todo!(),
            }
        }
    }

    (inlined_funcs_proto, inlined_funcs_impl)
}

/// The wrapper for one static inline function, from its declaration `func_proto` (return type, name and arguments,
/// ending in `;`): the prototype `<return type> inlined_<name>(<arguments>);` and a definition that calls the inline
/// function. Works for any name (libfabric's are mostly `fi_*`, but provider headers have others, such as
/// `fid_efa_comp_action_get_id` in rdma/fi_ext_efa.h). `None` if the declaration cannot be parsed.
pub fn generate_wrapper_proto_and_body(func_proto: &str) -> Option<(String, String)> {
    let re = Regex::new(
        r"(?x)
        ^\s*
        (.*?)[\s*]+         # Return type, and the space or pointer stars before the name
        (\w+)\s*             # Function name
        \(\s*(.*)\s*\)       # Arguments
        \s*;\s*$             # Ending semicolon
    ",
    )
    .unwrap();

    let caps = re.captures(func_proto)?;
    if caps.get(1).map_or(true, |m| m.as_str().trim().is_empty()) {
        return None; // no return type: not a function declaration
    }
    let name = caps.get(2)?;
    let args = caps.get(3).map_or("", |m| m.as_str());

    // Split arguments while handling function pointers enclosed in parentheses
    let argument_re = Regex::new(r"(\s*[^,()]+((\([^)]*\))\([^)]*\))?)").unwrap();
    let args_list: Vec<String> = argument_re
        .captures_iter(args)
        .map(|cap| {
            if let Some(func_ptr) = cap.get(3) {
                func_ptr
                    .as_str()
                    .trim()
                    .replace("*", "")
                    .replace("(", "")
                    .replace(")", "")
            } else {
                cap.get(0)
                    .unwrap()
                    .as_str()
                    .trim()
                    .to_string()
                    .replace("*", "")
                    .replace("void", "")
            }
        })
        .collect();

    let call_args: Vec<String> = args_list
        .iter()
        .map(|arg| {
            if !arg.is_empty() {
                arg.split_whitespace().last().unwrap().to_string()
            } else {
                arg.to_string()
            }
        })
        .collect();

    // <return type> inlined_<name>(<arguments>), whitespace as in the header
    let end = func_proto.rfind(';')?;
    let signature = format!(
        "{}inlined_{}",
        func_proto[..name.start()].trim_start(),
        func_proto[name.start()..end].trim_end()
    );
    let wrapper_proto = format!("{signature};");
    let wrapper_impl = format!(
        "{signature}\n{{\n\treturn {}({});\n}}\n",
        name.as_str(),
        call_args.join(", ")
    );
    Some((wrapper_proto, wrapper_impl))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fi_prefixed_function() {
        let (proto, body) =
            generate_wrapper_proto_and_body(" int fi_close(struct fid *fid);").unwrap();
        assert_eq!(proto, "int inlined_fi_close(struct fid *fid);");
        assert_eq!(
            body,
            "int inlined_fi_close(struct fid *fid)\n{\n\treturn fi_close(fid);\n}\n"
        );
    }

    #[test]
    fn name_without_fi_prefix() {
        // rdma/fi_ext_efa.h (libfabric 2.x, installed when the efa provider is built)
        let (proto, body) = generate_wrapper_proto_and_body(
            " uint32_t fid_efa_comp_action_get_id(struct fid_efa_comp_action *action);",
        )
        .unwrap();
        assert_eq!(
            proto,
            "uint32_t inlined_fid_efa_comp_action_get_id(struct fid_efa_comp_action *action);"
        );
        assert!(body.starts_with(
            "uint32_t inlined_fid_efa_comp_action_get_id(struct fid_efa_comp_action *action)\n{"
        ));
        assert!(body.contains("return fid_efa_comp_action_get_id(action);"));
    }

    #[test]
    fn fi_in_return_type_only() {
        let (proto, body) = generate_wrapper_proto_and_body(
            " struct fi_info *dup_info(const struct fi_info *info);",
        )
        .unwrap();
        assert_eq!(
            proto,
            "struct fi_info *inlined_dup_info(const struct fi_info *info);"
        );
        assert!(body.contains("return dup_info(info);"));
    }

    #[test]
    fn pointer_to_pointer_return() {
        let (proto, _) = generate_wrapper_proto_and_body(" char **fi_names(void);").unwrap();
        assert_eq!(proto, "char **inlined_fi_names(void);");
    }

    #[test]
    fn unparsable_declaration_is_skipped() {
        assert!(generate_wrapper_proto_and_body(" fi_no_return_type(int x);").is_none());
        assert!(generate_wrapper_proto_and_body("not a declaration").is_none());
    }

    /// Every static inline function in the headers libfabric installs (with every provider that installs one) gets a
    /// well-formed wrapper.
    #[test]
    fn every_installed_header() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("libfabric");
        let mut headers: Vec<std::path::PathBuf> = Vec::new();
        for dir in ["include/rdma", "include/rdma/providers"] {
            for entry in std::fs::read_dir(root.join(dir)).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_some_and(|e| e == "h") {
                    headers.push(path);
                }
            }
        }
        for h in [
            "prov/cxi/include/fi_cxi_ext.h",
            "prov/cxi/include/fi_cxi_gpu_ext.h",
            "prov/efa/src/fi_ext_efa.h",
            "prov/efa/src/fi_xpu_device_efa.h",
            "prov/usnic/src/fi_ext_usnic.h",
            "prov/psm2/include/fi_ext_psm2.h",
        ] {
            headers.push(root.join(h));
        }
        let mut total = 0;
        for h in &headers {
            let text = std::fs::read_to_string(h).unwrap();
            let expected = text
                .lines()
                .filter(|l| l.starts_with("static inline"))
                .count();
            let (protos, bodies) = read_file(h.to_str().unwrap());
            assert_eq!(protos.len(), expected, "{}", h.display());
            assert_eq!(bodies.len(), expected, "{}", h.display());
            for (p, b) in protos.iter().zip(&bodies) {
                assert!(p.ends_with(");"), "{}: {p}", h.display());
                assert!(p.contains("inlined_"), "{}: {p}", h.display());
                assert!(
                    b.contains("\treturn ") && b.ends_with(");\n}\n"),
                    "{}: {b}",
                    h.display()
                );
            }
            total += expected;
        }
        assert!(total > 100, "only {total} static inline functions found");
        assert!(headers.iter().any(|h| h.ends_with("fi_ext_efa.h")));
    }
}
