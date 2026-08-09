//! Middle of the chain. Recompiling this is what makes a `leaf` mutation
//! visible to `top_test`; rustc's Strict Version Hash rejects a stale `mid`.

pub fn scale_and_add(x: i32, y: i32) -> i32 {
    chain_leaf::scale(x) + y
}
