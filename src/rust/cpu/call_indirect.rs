#[no_mangle]
pub fn call_jit_module(f: fn(u16, u32), initial_state: u16, wasm_table_index_shl16: u32) {
    f(initial_state, wasm_table_index_shl16);
}
