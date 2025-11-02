mod sdrconfig;

use std::io::Write;
use std::net::{IpAddr, TcpListener};

use clap::Parser;
use libdump1090_rs::demod_2400::demodulate2400;
use libdump1090_rs::utils;
use num_complex::Complex;
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use sdrconfig::{SdrConfig, DEFAULT_CONFIG};
use soapysdr::Direction;

const DIRECTION: Direction = Direction::Rx;

const CUSTOM_CONFIG_HELP: &str =
    "Filepath for config.toml file overriding or adding sdr config values for soapysdr";
const CUSTOM_CONFIG_LONG_HELP: &str = r#"Filepath for config.toml file overriding or adding sdr config values for soapysdr

An example of overriding the included config of `config.toml` for the rtlsdr:

[[sdr]]
driver = "rtlsdr"

[[sdrs.setting]]
key = "biastee"
value = "true"

[[sdr.gain]]
key = "GAIN"
value = 20.0
"#;

#[derive(Debug, Parser)]
#[clap(
    version,
    name = "dump1090_rs",
    author = "wcampbell0x2a",
    about = "ADS-B Demodulator and Server"
)]
struct Options {
    /// ip address to bind with for client connections
    #[clap(long, default_value = "127.0.0.1")]
    host: IpAddr,

    /// port to bind with for client connections
    #[clap(long, default_value = "30002")]
    port: u16,

    /// soapysdr driver name (sdr device) from default `config.toml` or `--custom-config`
    ///
    /// This is used both for instructing soapysdr how to find the sdr and what sdr is being used,
    /// as well as the key value in the `config.toml` file. This must match exactly with the
    /// `.driver` field in order for this application to use the provided config settings.
    #[clap(long, default_value = "rtlsdr")]
    driver: String,

    /// specify extra values for soapysdr driver specification
    #[clap(long)]
    driver_extra: Vec<String>,

    #[clap(long, help = CUSTOM_CONFIG_HELP, long_help = CUSTOM_CONFIG_LONG_HELP)]
    custom_config: Option<String>,

    /// don't display hex output of messages
    #[clap(long)]
    quiet: bool,
}

/// Downsample a 3.0 MSPS Complex<i16> buffer to 2.4 MSPS Complex<i16>
/// using a polyphase FIR (ratio = 0.8 = 4/5)
pub fn decimate_3m_to_2_4m_i16(input: &[Complex<i16>]) -> Vec<Complex<i16>> {
    let re_interp = SincInterpolationParameters {
        sinc_len: 64,                                // FIR filter length per side
        f_cutoff: 0.95,                              // Cutoff (fraction of Nyquist)
        oversampling_factor: 32,                     // Filter table precision
        interpolation: SincInterpolationType::Cubic, // or Linear for speed
        window: WindowFunction::BlackmanHarris2,     // good default window
    };

    let im_interp = SincInterpolationParameters {
        sinc_len: 64,                                // FIR filter length per side
        f_cutoff: 0.95,                              // Cutoff (fraction of Nyquist)
        oversampling_factor: 32,                     // Filter table precision
        interpolation: SincInterpolationType::Cubic, // or Linear for speed
        window: WindowFunction::BlackmanHarris2,     // good default window
    };

    let ratio = 0.8_f64;
    let mut resampler_re = SincFixedIn::<f32>::new(ratio, 64.0, re_interp, 4096, 1).unwrap();
    let mut resampler_im = SincFixedIn::<f32>::new(ratio, 64.0, im_interp, 4096, 1).unwrap();

    let re: Vec<f32> = input.iter().map(|c| c.re as f32 / 32768.0).collect();
    let im: Vec<f32> = input.iter().map(|c| c.im as f32 / 32768.0).collect();

    let re_out = resampler_re.process(&[re], None).unwrap();
    let im_out = resampler_im.process(&[im], None).unwrap();

    re_out[0]
        .iter()
        .zip(im_out[0].iter())
        .map(|(&r, &i)| Complex {
            re: (r * 32767.0).clamp(-32768.0, 32767.0) as i16,
            im: (i * 32767.0).clamp(-32768.0, 32767.0) as i16,
        })
        .collect()
}

// main will exit as 0 for success, 1 on error
fn main() {
    // read in default compiled config
    let mut config: SdrConfig = toml::from_str(DEFAULT_CONFIG).unwrap();

    // parse opts
    let options = Options::parse();

    // parse config from custom filepath
    if let Some(config_filepath) = options.custom_config {
        let custom_config: SdrConfig =
            toml::from_str(&std::fs::read_to_string(&config_filepath).unwrap()).unwrap();
        println!("[-] read in custom config: {config_filepath}");
        // push new configs to the front, so that the `find` method finds these first
        for sdr in custom_config.sdrs {
            config.sdrs.insert(0, sdr);
        }
    }

    // setup soapysdr driver
    let mut driver = String::new();
    driver.push_str(&format!("driver={}", options.driver));

    for e in options.driver_extra {
        driver.push_str(&format!(",{e}"));
    }

    println!("[-] using soapysdr driver_args: {driver}");
    let d = match soapysdr::Device::new(&*driver) {
        Ok(d) => d,
        Err(e) => {
            println!("[!] soapysdr error: {e}");
            return;
        }
    };

    let samplerate;

    // check if --driver exists in config, with selected driver
    let channel = if let Some(sdr) = config.sdrs.iter().find(|a| a.driver == options.driver) {
        println!("[-] using config: {sdr:#?}");
        // set user defined config settings
        let channel = sdr.channel;
        samplerate = sdr.samplerate;

        for gain in &sdr.gain {
            println!("[-] Writing gain: {} = {}", gain.key, gain.value);
            d.set_gain_element(DIRECTION, channel, &*gain.key, gain.value).unwrap();
        }
        if let Some(setting) = &sdr.setting {
            for setting in setting {
                println!("[-] Writing setting: {} = {}", setting.key, setting.value);
                d.write_setting(&*setting.key, &*setting.value).unwrap();
                println!(
                    "[-] Reading setting: {} = {}",
                    setting.key,
                    d.read_setting(&*setting.key).unwrap()
                );
            }
        }

        if let Some(antenna) = &sdr.antenna {
            println!("setting antenna: {}", antenna.name);
            d.set_antenna(DIRECTION, channel, antenna.name.clone()).unwrap();
        }

        // now we set defaults
        d.set_frequency(DIRECTION, channel, 1_090_000_000.0, ()).unwrap();
        println!("[-] frequency: {:?}", d.frequency(DIRECTION, channel));

        let _ = d.set_sample_rate(DIRECTION, channel, samplerate);
        println!("[-] sample rate: {:?}", d.sample_rate(DIRECTION, 0));
        channel
    } else {
        panic!("[-] selected --driver gain values not found in custom or default config");
    };

    let mut stream = d.rx_stream::<Complex<i16>>(&[channel]).unwrap();

    let mut buf = vec![Complex::new(0, 0); stream.mtu().unwrap()];
    stream.activate(None).unwrap();

    // bind to listener port
    let listener = TcpListener::bind((options.host, options.port)).unwrap();
    listener.set_nonblocking(true).expect("Cannot set non-blocking");

    let mut sockets = vec![];

    loop {
        // add more clients
        if let Ok((s, _addr)) = listener.accept() {
            sockets.push(s);
        }

        // try and read from sdr device
        match stream.read(&mut [&mut buf], 5_000_000) {
            Ok(len) => {
                //utils::save_test_data(&buf[..len]);
                // demodulate new data
                //let buf = &buf[..len];
                let buf = match samplerate {
                    3_000_000.0 => decimate_3m_to_2_4m_i16(&buf[..len]),
                    _ => (&buf[..len]).to_vec(),
                };
                let outbuf = utils::to_mag(&buf);
                let resulting_data = demodulate2400(&outbuf).unwrap();

                // send new data to connected clients
                if !resulting_data.is_empty() {
                    let resulting_data: Vec<String> = resulting_data
                        .iter()
                        .map(|a| {
                            let msg = a.buffer();
                            let h = hex::encode(msg);
                            let a = format!("*{h};\n");
                            if !options.quiet {
                                println!("{}", &a[..a.len() - 1]);
                            }
                            a
                        })
                        .collect();

                    let mut remove_indexs = vec![];
                    for (i, mut socket) in &mut sockets.iter().enumerate() {
                        for msg in &resulting_data {
                            // write, or add to remove list if ConnectionReset
                            if let Err(e) = socket.write_all(msg.as_bytes()) {
                                if e.kind() == std::io::ErrorKind::ConnectionReset {
                                    remove_indexs.push(i);
                                    break;
                                }
                            }
                        }
                    }

                    // remove
                    for i in remove_indexs {
                        sockets.remove(i);
                    }
                }
            }
            Err(e) => {
                // exit on sdr timeout
                let code = e.code;
                if matches!(code, soapysdr::ErrorCode::Timeout) {
                    println!("[!] exiting: could not read SDR device");
                    // exit with error code as 1 so that systemctl can restart
                    std::process::exit(1);
                }
            }
        }
    }
}
