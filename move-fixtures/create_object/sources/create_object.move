module create_object::create_object;

public struct SimpleObject has key, store {
    id: UID,
}

public fun create_object(ctx: &mut TxContext) {
    let obj = SimpleObject {
        id: object::new(ctx),
    };

    transfer::transfer(obj, tx_context::sender(ctx));
}

public fun create_shared_object(ctx: &mut TxContext) {
    let obj = SimpleObject {
        id: object::new(ctx),
    };
    transfer::share_object(obj);
}
