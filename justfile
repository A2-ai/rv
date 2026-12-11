run *args:
    cargo run --features=cli,self-update -- {{args}}

build: 
    cargo build --features=cli,self-update

test:
    cargo test --features=cli,self-update

install:
    cargo install --path . --features=cli,self-update

bioc:
    cargo run --example=bioc
    cargo fmt