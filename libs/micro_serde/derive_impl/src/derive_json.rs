use makepad_micro_proc_macro::*;
use makepad_micro_proc_macro::proc_macro::TokenStream;

fn get_json_field_name(field: &StructField) -> String {
    // Check for #[rename(OtherName)] attribute
    for attr in &field.attrs {
        if attr.name == "rename" {
            if let Some(ref args) = attr.args {
                // Parse the argument as an identifier
                let mut parser = TokenParser::new(args.clone());
                if let Some(name) = parser.eat_any_ident() {
                    return name;
                }
            }
        }
    }
    // Fall back to the field name, stripping leading underscore if present
    if let Some(v) = field.name.strip_prefix("_") {
        v.to_string()
    } else {
        field.name.clone()
    }
}

fn is_option(field: &StructField) -> bool {
    field.ty.clone().into_iter().next().unwrap().to_string() == "Option"
}

/// The value built from the field slots (`_name`): a missing `Option` field is
/// `None`, a missing other field an error naming the first one. All required
/// slots are matched at once, so a missing one leaves by a single exit that
/// drops every slot alike, rather than by an exit per field.
fn emit_construct(tb: &mut TokenBuilder, variant: Option<&str>, fields: &[StructField]) {
    let required: Vec<&StructField> = fields.iter().filter(|field| !is_option(field)).collect();
    if !required.is_empty() {
        tb.add("match (");
        for field in &required {
            tb.ident(&format!("_{}", field.name)).add(",");
        }
        tb.add(") { (");
        for field in &required {
            tb.add("Some (").ident(&format!("_{}", field.name)).add(") ,");
        }
        tb.add(") =>");
    }
    match variant {
        Some(variant) => tb.add("Self ::").ident(variant),
        None => tb.add("Self"),
    };
    tb.add("{");
    for field in fields {
        tb.ident(&field.name).add(":").ident(&format!("_{}", field.name));
        if is_option(field) {
            tb.add(". flatten ( )");
        }
        tb.add(",");
    }
    tb.add("}");
    if let Some((last, rest)) = required.split_last() {
        tb.add(", (");
        for field in &required {
            tb.ident(&format!("_{}", field.name)).add(",");
        }
        tb.add(") => return std :: result :: Result :: Err ( s . err_nf (");
        for field in rest {
            tb.add("if").ident(&format!("_{}", field.name)).add(". is_none ( ) {");
            tb.string(&get_json_field_name(field)).add("} else");
        }
        tb.add("{").string(&get_json_field_name(last)).add("} ) ) , }");
    }
}

pub fn derive_ser_json_impl(input: TokenStream) -> TokenStream {
    let mut parser = TokenParser::new(input);
    let mut tb = TokenBuilder::new();

    parser.eat_attributes();
    parser.eat_ident("pub");
    if parser.eat_ident("struct") {
        if let Some(name) = parser.eat_any_ident() {
            let generic = parser.eat_generic();
            let types = parser.eat_all_types();
            let where_clause = parser.eat_where_clause(Some("SerJson"));

            tb.add("impl").stream(generic.clone());
            tb.add("SerJson for")
                .ident(&name)
                .stream(generic)
                .stream(where_clause);
            tb.add("{ fn ser_json ( & self , d : usize , s : & mut SerJsonState ) {");

            if let Some(types) = types {
                tb.add("s . out . push (").chr('[').add(") ;");
                for i in 0..types.len() {
                    tb.add("self .")
                        .unsuf_usize(i)
                        .add(". ser_json ( d , s ) ;");
                    if i != types.len() - 1 {
                        tb.add("s . out . push (").chr(',').add(") ;");
                    }
                }
                tb.add("s . out . push (").chr(']').add(") ;");
            } else if let Some(fields) = parser.eat_all_struct_fields() {
                tb.add("s . st_pre ( ) ;");
                // named struct. Commas are emitted BEFORE each field behind a
                // runtime first-field flag: skipped `Option: None` fields used
                // to leave a trailing comma when they were last (valid for our
                // own DeJson, rejected by strict parsers - python json,
                // PowerShell ConvertFrom-Json, serde).
                // Which fields can be the first one written is known here:
                // everything up to the first non-Option field. A runtime flag
                // is only needed when Option fields come before it.
                let is_option: Vec<bool> = fields
                    .iter()
                    .map(|field| is_option(field))
                    .collect();
                let first_required = is_option.iter().position(|o| !o).unwrap_or(fields.len());
                let use_flag = first_required > 0;
                if use_flag {
                    tb.add("let mut _first_field = true ;");
                }
                for (index, field) in fields.iter().enumerate() {
                    let json_name = get_json_field_name(field);
                    let comma = if index <= first_required && use_flag {
                        "if _first_field { _first_field = false ; } else { s . conl ( ) ; }"
                    } else if index == 0 {
                        ""
                    } else {
                        "s . conl ( ) ;"
                    };
                    if is_option[index] {
                        tb.add("if let Some ( t ) = ")
                            .add("& self .")
                            .ident(&field.name)
                            .add("{");
                        tb.add(comma);
                        tb.add("s . field ( d + 1 ,").string(&json_name).add(") ;");
                        tb.add("t . ser_json ( d + 1 , s ) ;");
                        tb.add("} ;");
                    } else {
                        tb.add(comma);
                        tb.add("s . field ( d + 1 ,").string(&json_name).add(" ) ;");
                        tb.add("self .")
                            .ident(&field.name)
                            .add(". ser_json ( d + 1 , s ) ;");
                    }
                }
                if use_flag {
                    tb.add("let _ = _first_field ;");
                }
                tb.add("s . st_post ( d ) ;");
            } else {
                return parser.unexpected();
            }
            tb.add("} } ;");
            return tb.end();
        }
    } else if parser.eat_ident("enum") {
        if let Some(name) = parser.eat_any_ident() {
            let generic = parser.eat_generic();
            let where_clause = parser.eat_where_clause(Some("SerJson"));

            tb.add("impl").stream(generic.clone());
            tb.add("SerJson for")
                .ident(&name)
                .stream(generic)
                .stream(where_clause);
            tb.add("{ fn ser_json ( & self , d : usize , s : & mut SerJsonState ) {");
            tb.add("s . out . push (").chr('{').add(") ;");
            tb.add("match self {");

            if !parser.open_brace() {
                return parser.unexpected();
            }

            while !parser.eat_eot() {
                // parse ident
                parser.eat_attributes();
                if let Some(variant) = parser.eat_any_ident() {
                    if let Some(types) = parser.eat_all_types() {
                        tb.add("Self ::").ident(&variant).add("(");
                        for i in 0..types.len() {
                            tb.ident(&format!("n{}", i)).add(",");
                        }
                        tb.add(") => {");
                        tb.add("s . label (").string(&variant).add(") ;");
                        tb.add("s . out . push (").chr(':').add(") ;");
                        tb.add("s . out . push (").chr('[').add(") ;");

                        for i in 0..types.len() {
                            tb.ident(&format!("n{}", i)).add(". ser_json ( d , s ) ;");
                            if i != types.len() - 1 {
                                tb.add("s . out . push (").chr(',').add(") ;");
                            }
                        }
                        tb.add("s . out . push (").chr(']').add(") ;");
                        tb.add("}");
                    } else if let Some(fields) = parser.eat_all_struct_fields() {
                        // named variant
                        tb.add("Self ::").ident(&variant).add("{");
                        for field in fields.iter() {
                            tb.ident(&field.name).add(",");
                        }
                        tb.add("} => {");

                        tb.add("s . label (").string(&variant).add(") ;");
                        tb.add("s . out . push (").chr(':').add(") ;");
                        tb.add("s . st_pre ( ) ;");

                        let fields_len = fields.len();
                        for (i, field) in fields.iter().enumerate() {
                            let json_name = get_json_field_name(field);
                            if is_option(field) {
                                tb.add("if let Some ( t ) = ").ident(&field.name).add("{");
                                tb.add("s . field ( d + 1 ,").string(&json_name).add(") ;");
                                tb.add("t . ser_json ( d + 1 , s ) ;");
                                if i != fields_len - 1 {
                                    tb.add("s . conl ( ) ;");
                                }
                                tb.add("} ;");
                            } else {
                                tb.add("s . field ( d + 1 ,").string(&json_name).add(" ) ;");
                                tb.ident(&field.name).add(". ser_json ( d + 1 , s ) ;");
                                if i != fields_len - 1 {
                                    tb.add("s . conl ( ) ;");
                                }
                            }
                        }
                        tb.add("s . st_post ( d ) ; }");
                    } else if parser.is_punct_alone(',') || parser.is_eot() {
                        // bare variant
                        tb.add("Self ::").ident(&variant).add("=> {");
                        tb.add("s . label (").string(&variant).add(") ;");
                        tb.add("s . out . push_str (").string(":[]").add(") ; }");
                    } else {
                        return parser.unexpected();
                    }
                    parser.eat_punct_alone(',');
                } else {
                    return parser.unexpected();
                }
            }
            tb.add("}");
            tb.add("s . out . push (").chr('}').add(") ;");
            tb.add("} } ;");
            return tb.end();
        }
    }
    parser.unexpected()
}

pub fn derive_de_json_impl(input: TokenStream) -> TokenStream {
    let mut parser = TokenParser::new(input);
    let mut tb = TokenBuilder::new();

    parser.eat_attributes();
    parser.eat_ident("pub");
    if parser.eat_ident("struct") {
        if let Some(name) = parser.eat_any_ident() {
            let generic = parser.eat_generic();
            let types = parser.eat_all_types();
            let where_clause = parser.eat_where_clause(Some("DeJson"));

            tb.add("impl").stream(generic.clone());
            tb.add("DeJson for")
                .ident(&name)
                .stream(generic)
                .stream(where_clause);
            tb.add("{ fn de_json ( s : &  mut  DeJsonState , i : & mut std :: str :: Chars )");
            tb.add("-> std :: result :: Result < Self ,  DeJsonErr > { ");

            if let Some(types) = types {
                tb.add("s . block_open ( i ) ? ;");
                tb.add("let r = Self");
                tb.add("(");
                for _ in 0..types.len() {
                    tb.add("{ let r = DeJson :: de_json ( s , i ) ? ; s . eat_comma_block ( i ) ? ; r } ,");
                }
                tb.add(") ;");
                tb.add("s . block_close ( i ) ? ;");
                tb.add("std :: result :: Result :: Ok ( r )");
            } else if let Some(fields) = parser.eat_all_struct_fields() {
                tb.add("s . curly_open ( i ) ? ;");
                for field in &fields {
                    tb.add("let mut")
                        .ident(&format!("_{}", field.name))
                        .add("= None ;");
                }
                tb.add("while let Some ( _ ) = s . next_str ( ) {");
                tb.add("match s . strbuf . as_ref ( ) {");
                for field in &fields {
                    let json_name = get_json_field_name(field);
                    tb.string(&json_name).add("=>");
                    tb.add("s . de_field_into ( i , & mut")
                        .ident(&format!("_{}", field.name))
                        .add(") ? ,");
                }
                tb.add("_ => s . de_unknown_field ( i ) ? ,");
                tb.add("} ; s . eat_comma_curly ( i ) ? ;");
                tb.add("} ; s . curly_close ( i ) ? ;");

                tb.add("std :: result :: Result :: Ok (");
                emit_construct(&mut tb, None, &fields);
                tb.add(")");
            } else {
                return parser.unexpected();
            }
            tb.add("} } ;");
            return tb.end();
        }
    } else if parser.eat_ident("enum") {
        if let Some(name) = parser.eat_any_ident() {
            let generic = parser.eat_generic();
            let where_clause = parser.eat_where_clause(Some("DeJson"));

            tb.add("impl").stream(generic.clone());
            tb.add("DeJson for")
                .ident(&name)
                .stream(generic)
                .stream(where_clause);
            tb.add("{ fn de_json ( s : & mut  DeJsonState , i : & mut std :: str :: Chars )");
            tb.add("-> std :: result :: Result < Self , DeJsonErr > { ");
            tb.add("s . curly_open ( i ) ? ;");
            tb.add("let _ = s . string ( i ) ? ;");
            tb.add("s . colon ( i ) ? ;");
            tb.add("let r = std :: result :: Result :: Ok ( match s . strbuf . as_ref ( ) {");

            if !parser.open_brace() {
                return parser.unexpected();
            }
            while !parser.eat_eot() {
                // parse ident
                parser.eat_attributes();
                if let Some(variant) = parser.eat_any_ident() {
                    tb.string(&variant).add("=> {");
                    if let Some(types) = parser.eat_all_types() {
                        tb.add("s . block_open ( i ) ? ;");
                        tb.add("let r = Self ::").ident(&variant).add("(");
                        for _ in 0..types.len() {
                            tb.add("{ let r = DeJson :: de_json ( s , i ) ? ; s . eat_comma_block ( i ) ? ; r } ,");
                        }
                        tb.add(") ;");
                        tb.add("s . block_close ( i ) ? ; r");
                    } else if let Some(fields) = parser.eat_all_struct_fields() {
                        // named variant
                        tb.add("s . curly_open ( i ) ? ;");
                        for field in &fields {
                            tb.add("let mut")
                                .ident(&format!("_{}", field.name))
                                .add("= None ;");
                        }
                        tb.add("while let Some ( _ ) = s . next_str ( ) {");
                        tb.add("match s . strbuf . as_ref ( ) {");
                        for field in &fields {
                            let json_name = get_json_field_name(field);
                            tb.string(&json_name).add("=>");
                            tb.add("s . de_field_into ( i , & mut")
                                .ident(&format!("_{}", field.name))
                                .add(") ? ,");
                        }
                        tb.add("_ => s . de_unknown_field ( i ) ? ,");
                        tb.add("} s . eat_comma_curly ( i ) ? ;");
                        tb.add("} s . curly_close ( i ) ? ;");

                        emit_construct(&mut tb, Some(&variant), &fields);
                    } else if parser.is_punct_alone(',') || parser.is_eot() {
                        // bare variant
                        tb.add("s . de_unit_variant ( i ) ? ; Self ::")
                            .ident(&variant);
                    } else {
                        return parser.unexpected();
                    }

                    tb.add("}");
                    parser.eat_punct_alone(',');
                } else {
                    return parser.unexpected();
                }
            }
            tb.add("_ => return std :: result :: Result :: Err ( s . err_exp ( & s . strbuf ) )");
            tb.add("} ) ; s . curly_close ( i ) ? ; r } }");
            return tb.end();
        }
    }
    parser.unexpected()
}
