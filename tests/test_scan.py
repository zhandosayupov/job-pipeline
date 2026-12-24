from jobpipe.worker.scan import scan_form


def test_greenhouse_checkbox_fieldset_takes_its_legend_as_the_question():
    # Stripe, 2026-12-07: the question was asked as "question_70013190[]".
    html = ('<form><fieldset class="checkbox" id="question_70013190[]" aria-required="true">'
            '<legend class="label">Please select the country or countries you anticipate working in. '
            '<span class="required">*</span></legend>'
            '<div><input type="checkbox" id="q_1" name="question_70013190[]" value="1"><label for="q_1">Germany</label>'
            '</div><div><input type="checkbox" id="q_2" name="question_70013190[]" value="2">'
            '<label for="q_2">Poland</label></div></fieldset></form>')
    [f] = scan_form(html)
    assert f.label.startswith("Please select the country") and f.kind == "checkboxes"
    assert f.options == ["Germany", "Poland"] and f.required


def test_ashby_fieldset_inside_its_field_path_is_one_required_question():
    # Cuspai, 2026-12-14: the required mark is only the label's class, and the fieldset hid the question's
    # data-field-path, so three required questions were left blank and the submit was refused.
    html = ('<form><div data-field-path="5b95"><fieldset class="ashby-application-form-input-checkbox-group">'
            '<label class="_heading_f7 _required_f7 ashby-application-form-question-title" for="5b95">'
            'Preferred locations</label>'
            '<div><input type="checkbox" name="UK - London (I have the right)" id="a_5b95_1">'
            '<label for="a_5b95_1">UK - London (I have the right)</label></div>'
            '<div><input type="checkbox" name="N/A - none of these" id="a_5b95_2">'
            '<label for="a_5b95_2">N/A - none of these</label></div></fieldset></div>'
            '<div data-field-path="d720"><fieldset class="ashby-application-form-input-radio-group">'
            '<label class="_required_f7" for="d720">Hybrid working commitment</label>'
            '<div><input type="radio" name="a_d720" id="a_d720_1"><label for="a_d720_1">3+ days</label></div>'
            '<div><input type="radio" name="a_d720" id="a_d720_2"><label for="a_d720_2">Remote only</label></div>'
            '</fieldset></div></form>')
    where, hybrid = scan_form(html)
    assert (where.kind, where.key, where.label, where.required) == (
        "checkboxes", '[data-field-path="5b95"] input[type="checkbox"]', "Preferred locations", True)
    assert where.options == ["UK - London (I have the right)", "N/A - none of these"]
    assert (hybrid.kind, hybrid.key, hybrid.label, hybrid.required) == (
        "radio", '[name="a_d720"]', "Hybrid working commitment", True)
    assert hybrid.options == ["3+ days", "Remote only"]


def test_workable_upload_is_named_by_aria_labelledby():
    # Modash, 2026-12-13: the file input sits in a <label> saying «Choose file»; its field label is referenced
    # by aria-labelledby, so the CV upload was asked of the owner as an unknown file.
    html = ('<span><strong>*</strong></span><span id="x1_label"><strong>Resume</strong></span>'
            '<div data-role="dropzone"><label><input type="file" id="input_files_1" required '
            'aria-labelledby="x1_label description_input_files_1"><a>Choose file</a> or drag</label></div>')
    fields = scan_form(html)
    assert [(f.kind, f.label, f.required) for f in fields] == [("file", "Resume", True)]
