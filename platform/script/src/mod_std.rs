use crate::heap::*;
use crate::makepad_live_id::live_id::*;
use crate::native::*;
use crate::value::*;
use crate::*;

pub fn define_std_module(heap: &mut ScriptHeap, native: &mut ScriptNative) {
    let std = heap.new_module(id!(std));

    native.add_method_fn(
        heap,
        std,
        id_lut!(assert),
        script_args!(v = NIL, message = NIL),
        |vm, args| {
            if script_value!(vm, args.v).as_bool() == Some(true) {
                return NIL;
            }
            let message = script_value!(vm, args.message);
            if let Some(error) = vm.string_with(message, |vm, text| {
                script_err_assert_fail!(vm.bx.threads.cur_ref().trap, "assertion failed: {text}")
            }) {
                return error;
            }
            script_err_assert_fail!(vm.bx.threads.cur_ref().trap, "assertion failed")
        },
    );

    //native.add_method(heap, std, id!(err), script_args!(), |vm, _args|{
    //   return vm.thread.last_err
    //});

    let range = heap.new_with_proto(id!(range).into());
    heap.set_value_def(std, id!(Range).into(), range.into());

    native.add_method_fn(
        heap,
        range,
        id_lut!(step),
        script_args!(x = 0.0),
        |vm, args| {
            if let Some(sself) = script_value!(vm, args.self).as_object() {
                if let Some(x) = script_value!(vm, args.x).as_f64() {
                    set_script_value!(vm, sself.step = x);
                }
                return sself.into();
            }
            NIL
        },
    );

    native.add_method_fn(
        heap,
        std,
        id_lut!(log),
        script_args_def!(what = NIL),
        |vm, args| {
            let what = script_value!(vm, args.what);
            vm.log(what);
            NIL
        },
    );

    native.add_method_fn(
        heap,
        std,
        id_lut!(print),
        script_args_def!(what = NIL),
        |vm, args| {
            if !vm.bx.allow_debug_output { return NIL; }
            let what = script_value!(vm, args.what);
            if vm
                .string_with(what, |_vm, str| {
                    print!("{}", str);
                })
                .is_none()
            {
                let len = vm.bx.heap.cast_to_string_len(what);
                let _ = vm.bx.heap.temp_string_with_preflight(
                    len,
                    "formatting print output",
                    |heap, temp| {
                        heap.cast_to_string(what, temp);
                        print!("{}", temp)
                    },
                );
            }
            NIL
        },
    );

    native.add_method_fn(
        heap,
        std,
        id_lut!(println),
        script_args_def!(what = NIL),
        |vm, args| {
            if !vm.bx.allow_debug_output { return NIL; }
            let what = script_value!(vm, args.what);
            if vm
                .string_with(what, |_vm, str| {
                    println!("{}", str);
                })
                .is_none()
            {
                let len = vm.bx.heap.cast_to_string_len(what);
                let is_empty = vm
                    .bx
                    .heap
                    .temp_string_with_preflight(
                        len,
                        "formatting println output",
                        |heap, temp| {
                            heap.cast_to_string(what, temp);
                            if temp.is_empty() {
                                return true;
                            }
                            println!("{}", temp);
                            false
                        },
                    )
                    .unwrap_or(false);
                if is_empty {
                    return script_err_unexpected!(
                        vm.bx.threads.cur_ref().trap,
                        "println called with empty converted string, value: {:?}",
                        what
                    );
                }
            }
            NIL
        },
    );

    //native.add_method(heap, std, id!(to_metal_shader), script_args!(entry=NIL), |vm, _args|{

    //   return vm.thread.last_err
    //});

    native.add_method_fn(
        heap,
        std,
        id_lut!(set_type_default),
        script_args!(obj = NIL),
        |vm, args| {
            if let Some(obj) = script_value!(vm, args.obj).as_object() {
                if vm.bx.heap.set_type_default(obj) {
                    return obj.into();
                }
            }
            NIL
        },
    );
}
