module create_object::create_object;

public struct SimpleObject has key, store {
    id: UID,
}

entry fun create_object(ctx: &mut TxContext) {
    let obj = SimpleObject {
        id: object::new(ctx),
    };

    transfer::transfer(obj, tx_context::sender(ctx));
}

entry fun create_object_fail(_: &mut TxContext) {
    abort 421
}
