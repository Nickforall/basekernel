#![no_std]
#![allow(dead_code)]

include!("sdk.rs");

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> i32 {
    print("basekernel WASM shell\n");

    let mut line = [0u8; 128];
    let mut byte = 0u8;

    loop {
        print("basekernel> ");
        let mut len = 0usize;

        // Read one byte at a time until Enter (`\r` or `\n`) so pasted
        // multi-line input is never lost. The UART IRQ handler echoes each key
        // as it arrives, so the shell just maintains the line buffer.
        loop {
            // SAFETY: `&mut byte` lives inside WASM linear memory.
            let n = unsafe { read(CAP_CONSOLE_OUT, 0, &raw mut byte, 1) };
            if n <= 0 {
                return 1;
            }
            match byte {
                b'\r' | b'\n' => break,
                0x7f | 0x08 => {
                    if len > 0 {
                        len -= 1;
                    }
                }
                _ => {
                    if len < line.len() {
                        line[len] = byte;
                        len += 1;
                    }
                }
            }
        }

        let Ok(text) = core::str::from_utf8(&line[..len]) else {
            print("invalid utf-8\n");
            continue;
        };
        let cmd = text.trim();
        match cmd {
            "" => {}
            "ping" => print("pong\n"),
            "exit" => {
                print("bye\n");
                return 0;
            }
            _ => {
                print("unknown command: ");
                print(cmd);
                print("\n");
            }
        }
    }
}
