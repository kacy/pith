// nbody: rust counterpart of bench/nbody.pith.
// build: rustc -O -o bench/nbody_rust bench/nbody.rs
fn energy(n: usize, x: &[f64], y: &[f64], z: &[f64], vx: &[f64], vy: &[f64], vz: &[f64], m: &[f64]) -> f64 {
    let mut e: f64 = 0.0;
    for i in 0..n {
        e = e + 0.5 * m[i] * (vx[i] * vx[i] + vy[i] * vy[i] + vz[i] * vz[i]);
        for j in i + 1..n {
            let dx = x[i] - x[j];
            let dy = y[i] - y[j];
            let dz = z[i] - z[j];
            e = e - m[i] * m[j] / (dx * dx + dy * dy + dz * dz).sqrt();
        }
    }
    e
}
fn advance(steps: i64, n: usize, x: &mut [f64], y: &mut [f64], z: &mut [f64], vx: &mut [f64], vy: &mut [f64], vz: &mut [f64], m: &[f64]) {
    let dt: f64 = 0.01;
    let mut s: i64 = 0;
    while s < steps {
        let mut i: usize = 0;
        while i < n {
            let xi = x[i];
            let yi = y[i];
            let zi = z[i];
            let mi = m[i];
            let mut ax = vx[i];
            let mut ay = vy[i];
            let mut az = vz[i];
            let mut j = i + 1;
            while j < n {
                let dx = xi - x[j];
                let dy = yi - y[j];
                let dz = zi - z[j];
                let d2 = dx * dx + dy * dy + dz * dz;
                let mag = dt / (d2 * d2.sqrt());
                let mj = m[j] * mag;
                ax = ax - dx * mj;
                ay = ay - dy * mj;
                az = az - dz * mj;
                let mm = mi * mag;
                vx[j] = vx[j] + dx * mm;
                vy[j] = vy[j] + dy * mm;
                vz[j] = vz[j] + dz * mm;
                j = j + 1;
            }
            vx[i] = ax;
            vy[i] = ay;
            vz[i] = az;
            i = i + 1;
        }
        i = 0;
        while i < n {
            x[i] = x[i] + dt * vx[i];
            y[i] = y[i] + dt * vy[i];
            z[i] = z[i] + dt * vz[i];
            i = i + 1;
        }
        s = s + 1;
    }
}
fn main() {
    let steps: i64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(1000000);
    let mut x: Vec<f64> = vec![0.0, 4.84143144246472090, 8.34336671824457987, 12.8943695621391310, 15.3796971148509165];
    let mut y: Vec<f64> = vec![0.0, -1.16032004402742839, 4.12479856412430479, -15.1111514016986312, -25.9193146099879641];
    let mut z: Vec<f64> = vec![0.0, -0.103622044471123109, -0.403523417114321381, -0.223307578892655734, 0.179258772950371181];
    let mut vx: Vec<f64> = vec![0.0, 0.606326392995832, -1.0107743461787924, 1.0827910064415354, 0.9790907322432898];
    let mut vy: Vec<f64> = vec![0.0, 2.811986844916260, 1.8256623712304119, 0.8687130181696082, 0.594698998647676];
    let mut vz: Vec<f64> = vec![0.0, -0.02521836165988763, 0.008415761376584154, -0.010832637401363636, -0.034755955504078104];
    let mut m: Vec<f64> = vec![39.47841760435743, 0.03769367487038949, 0.011286326131968767, 0.0017237240570597112, 0.0020336868699246304];
    let e0 = energy(5, &x, &y, &z, &vx, &vy, &vz, &m);
    advance(steps, 5, &mut x, &mut y, &mut z, &mut vx, &mut vy, &mut vz, &m);
    let e1 = energy(5, &x, &y, &z, &vx, &vy, &vz, &m);
    println!("checksum={}:{}", (e0 * 1000000000.0) as i64, (e1 * 1000000000.0) as i64);
}
