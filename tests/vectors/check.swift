import Foundation
import CryptoKit

func unhex(_ s: String) -> Data { var d = Data(); var i = s.startIndex; while i < s.endIndex { let j = s.index(i, offsetBy: 2); d.append(UInt8(s[i..<j], radix: 16)!); i = j }; return d }
func hex(_ d: Data) -> String { d.map { String(format: "%02x", $0) }.joined() }
func fields(_ parts: [Data]) -> Data { var out = Data(); for p in parts { var n = UInt32(p.count).bigEndian; out.append(Data(bytes: &n, count: 4)); out.append(p) }; return out }
func be64(_ v: UInt64) -> Data { var n = v.bigEndian; return Data(bytes: &n, count: 8) }
func b64url(_ d: Data) -> String { d.base64EncodedString().replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "=", with: "") }

let v = try! JSONSerialization.jsonObject(with: Data(contentsOf: URL(fileURLWithPath: CommandLine.arguments[1]))) as! [String: Any]
let origin = v["origin"] as! String
let m = v["machine"] as! [String: Any], dv = v["device"] as! [String: Any]
let machinePriv = try! P256.Signing.PrivateKey(rawRepresentation: unhex(m["private_scalar"] as! String))
let devicePriv = try! P256.Signing.PrivateKey(rawRepresentation: unhex(dv["private_scalar"] as! String))
func check(_ name: String, _ ok: Bool) { print(ok ? "ok  " : "FAIL", name); if !ok { exit(1) } }
check("machine public", hex(machinePriv.publicKey.x963Representation) == m["public"] as! String)
check("device public", hex(devicePriv.publicKey.x963Representation) == dv["public"] as! String)
let machinePub = machinePriv.publicKey.x963Representation, devicePub = devicePriv.publicKey.x963Representation
check("machine id", hex(Data(SHA256.hash(data: machinePub))) == m["id"] as! String)
check("device id", hex(Data(SHA256.hash(data: devicePub)).prefix(16)) == dv["id"] as! String)
let machineId = m["id"] as! String, deviceId = dv["id"] as! String
let p = v["pairing"] as! [String: Any]
let pn = unhex(p["phone_nonce"] as! String), mn = unhex(p["machine_nonce"] as! String)
let req = fields([Data("bhai-pair-request-v1".utf8), Data(origin.utf8), Data(machineId.utf8), devicePub, Data((dv["name"] as! String).utf8), pn])
check("pair request message", hex(req) == p["request_message"] as! String)
let reqSig = try! P256.Signing.ECDSASignature(rawRepresentation: unhex(p["request_signature"] as! String))
check("pair request signature verifies", devicePriv.publicKey.isValidSignature(reqSig, for: req))
let mySig = try! devicePriv.signature(for: req)
check("own raw signature is 64 bytes", mySig.rawRepresentation.count == 64)
let offer = fields([Data("bhai-pair-offer-v1".utf8), Data(origin.utf8), Data(machineId.utf8), devicePub, pn, mn, Data((p["pairing"] as! String).utf8)])
check("pair offer message", hex(offer) == p["offer_message"] as! String)
check("pair offer signature", machinePriv.publicKey.isValidSignature(try! P256.Signing.ECDSASignature(rawRepresentation: unhex(p["offer_signature"] as! String)), for: offer))
let codeHash = Data(SHA256.hash(data: fields([Data("bhai-pair-code-v1".utf8), machinePub, devicePub, pn, mn])))
let n = (UInt32(codeHash[0]) << 24) | (UInt32(codeHash[1]) << 16) | (UInt32(codeHash[2]) << 8) | UInt32(codeHash[3])
check("pair code", String(format: "%06u", n % 1_000_000) == p["code"] as! String)
let c = v["certificate"] as! [String: Any]
let certMsg = fields([Data("bhai-device-cert-v1".utf8), Data(machineId.utf8), Data(deviceId.utf8), devicePub, be64(UInt64(c["created"] as! Int))])
check("certificate message", hex(certMsg) == c["message"] as! String)
let l = v["login"] as! [String: Any]
check("login message", "bhai-rc-v2\n\(origin)\ndevice\n\(l["nonce"] as! String)" == l["message"] as! String)
let h = v["handshake"] as! [String: Any]
let pe = try! P256.KeyAgreement.PrivateKey(rawRepresentation: unhex(h["phone_ephemeral_scalar"] as! String))
let me = try! P256.KeyAgreement.PrivateKey(rawRepresentation: unhex(h["machine_ephemeral_scalar"] as! String))
check("phone ephemeral public", hex(pe.publicKey.x963Representation) == h["phone_ephemeral_public"] as! String)
let channel = unhex(h["channel"] as! String)
let hello = fields([Data("bhai-e2e-hello-v1".utf8), Data(origin.utf8), Data(machineId.utf8), Data(deviceId.utf8), pe.publicKey.x963Representation, be64(UInt64(h["phone_time"] as! Int))])
check("hello message", hex(hello) == h["hello_message"] as! String)
let accept = fields([Data("bhai-e2e-accept-v1".utf8), Data(origin.utf8), Data(machineId.utf8), Data(deviceId.utf8), pe.publicKey.x963Representation, me.publicKey.x963Representation, channel, be64(UInt64(h["machine_time"] as! Int))])
check("accept message", hex(accept) == h["accept_message"] as! String)
check("accept signature", machinePriv.publicKey.isValidSignature(try! P256.Signing.ECDSASignature(rawRepresentation: unhex(h["accept_signature"] as! String)), for: accept))
let shared = try! pe.sharedSecretFromKeyAgreement(with: me.publicKey)
check("shared secret", hex(shared.withUnsafeBytes { Data($0) }) == h["shared_secret"] as! String)
let salt = Data(SHA256.hash(data: hello + accept))
check("salt", hex(salt) == h["salt"] as! String)
let kpm = shared.hkdfDerivedSymmetricKey(using: SHA256.self, salt: salt, sharedInfo: Data("bhai-e2e-v1 phone to machine".utf8), outputByteCount: 32)
let kmp = shared.hkdfDerivedSymmetricKey(using: SHA256.self, salt: salt, sharedInfo: Data("bhai-e2e-v1 machine to phone".utf8), outputByteCount: 32)
check("phone to machine key", hex(kpm.withUnsafeBytes { Data($0) }) == h["phone_to_machine_key"] as! String)
check("machine to phone key", hex(kmp.withUnsafeBytes { Data($0) }) == h["machine_to_phone_key"] as! String)
for f in v["frames"] as! [[String: Any]] {
    let from = f["from"] as! String, counter = UInt64(f["counter"] as! Int)
    let key = from == "phone" ? kpm : kmp
    let nonce = Data(repeating: 0, count: 4) + be64(counter)
    let aad = fields([Data("bhai-e2e-frame-v1".utf8), channel, Data(from.utf8), be64(counter)])
    check("\(from) aad", hex(aad) == f["aad"] as! String)
    let box = try! AES.GCM.seal(Data((f["plaintext"] as! String).utf8), using: key, nonce: AES.GCM.Nonce(data: nonce), authenticating: aad)
    check("\(from) sealed", hex(box.ciphertext + box.tag) == f["sealed"] as! String)
    let env = f["envelope"] as! [String: Any]
    check("\(from) envelope ciphertext b64url", b64url(box.ciphertext + box.tag) == env["ciphertext"] as! String)
}
print("all good")
