import XCTest

// Fallback for hosts where SwiftPM's manifest fails to link or Xcode is absent.
// The same XCTest cases also belong to the SwiftPM test target.
XCTMain([
    testCase([
        ("testHelloAndTaggedCommandAreExactlyVersionOne", ProtocolTests.testHelloAndTaggedCommandAreExactlyVersionOne),
        ("testCorrectionAndClearUseDifferentShapes", ProtocolTests.testCorrectionAndClearUseDifferentShapes),
        ("testTypedExampleAndTrialEvaluationAreNotActions", ProtocolTests.testTypedExampleAndTrialEvaluationAreNotActions),
        ("testUInt64SessionAndUnknownFutureVersionAreNotTruncated", ProtocolTests.testUInt64SessionAndUnknownFutureVersionAreNotTruncated),
        ("testReplyRequestIDAndRejectionAreVerified", ProtocolTests.testReplyRequestIDAndRejectionAreVerified),
        ("testUnavailableBrokerNeverCreatesASession", ProtocolTests.testUnavailableBrokerNeverCreatesASession)
    ]),
    testCase([
        ("testRealTwoStepHandshakeAndCommandOnOneConnection", UnixSocketTests.testRealTwoStepHandshakeAndCommandOnOneConnection),
        ("testWrongResponseIDRejected", UnixSocketTests.testWrongResponseIDRejected),
        ("testInvalidHelloSessionDenied", UnixSocketTests.testInvalidHelloSessionDenied),
        ("testOversizedReplyRejected", UnixSocketTests.testOversizedReplyRejected),
        ("testTruncatedReplyRejected", UnixSocketTests.testTruncatedReplyRejected),
        ("testSocketWithWrongDirectoryPermissionsRejectedBeforeConnect", UnixSocketTests.testSocketWithWrongDirectoryPermissionsRejectedBeforeConnect)
    ])
])
